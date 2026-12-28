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

use super::Tenant;
use crate::cluster_dns;
use crate::types;
use crate::types::v1alpha1::encryption::KmsBackendType;
use crate::types::v1alpha1::network::rustfs_listen_address;
use crate::types::v1alpha1::persistence::{
    DEFAULT_PERSISTENCE_PATH, LEGACY_LOCAL_KMS_KEY_DIR, data_volume_mount_path,
    default_local_kms_key_directory,
};
use crate::types::v1alpha1::pool::Pool;
use crate::types::v1alpha1::security_context::{
    MAX_KUBERNETES_ID, PodSecurityContextOverride, effective_run_as_non_root,
    security_context_pair_delegates_to_platform,
};
use crate::types::v1alpha1::tls::{
    TLS_HASH_ANNOTATION, TLS_SERVER_VOLUME_NAME, TlsPlan, http_probe, mtls_readiness_probe,
    mtls_rustfs_readiness_probe, mtls_strict_rustfs_readiness_probe, tcp_probe,
};
use k8s_openapi::DeepMerge;
use k8s_openapi::api::apps::v1;
use k8s_openapi::api::core::v1 as corev1;
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
use k8s_openapi::apimachinery::pkg::apis::meta::v1 as metav1;
use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};

const LOCAL_KMS_KEY_DIR_ENV: &str = "RUSTFS_KMS_KEY_DIR";
const LOCAL_KMS_LOCAL_KEY_DIR_ENV: &str = "RUSTFS_KMS_LOCAL_KEY_DIR";
const LOCAL_KMS_MASTER_KEY_ENV: &str = "RUSTFS_KMS_LOCAL_MASTER_KEY";
const KMS_ALLOW_INSECURE_DEV_DEFAULTS_ENV: &str = "RUSTFS_KMS_ALLOW_INSECURE_DEV_DEFAULTS";
const RPC_SECRET_ENV: &str = "RUSTFS_RPC_SECRET";
const ADMIN_LEGACY_ON_S3_ENV: &str = "RUSTFS_ADMIN_LEGACY_ON_S3";
const OIDC_EXTRA_CA_ENV: &str = "RUSTFS_EXTRA_CA_CERT";
const OIDC_EXTRA_CA_VOLUME: &str = "rustfs-oidc-extra-ca";
const OIDC_EXTRA_CA_MOUNT_PATH: &str = "/var/run/rustfs/oidc-extra-ca";
const OIDC_EXTRA_CA_FILE: &str = "ca.pem";
const VOLUME_CLAIM_TEMPLATE_PREFIX: &str = "vol";
const DEFAULT_RUN_AS_USER: i64 = 10001;
const DEFAULT_RUN_AS_GROUP: i64 = 10001;
const DEFAULT_FS_GROUP: i64 = 10001;
const LAST_TOKIO_IO_URING_BETA: u32 = 8;
pub const RUNTIME_DEFAULT_IMAGE_ACK_ANNOTATION: &str =
    "operator.rustfs.com/runtime-default-image-ack";

// Kubernetes caps Localhost AppArmor names at PATH_MAX - 1 bytes.
const MAX_APP_ARMOR_LOCALHOST_PROFILE_LENGTH: usize = 4095;

/// Pod template annotation keys claimed by our SSA manager and by other writers.
pub(crate) fn pod_annotation_owners(sts: &v1::StatefulSet) -> (BTreeSet<&str>, BTreeSet<&str>) {
    let mut operator = BTreeSet::new();
    let mut others = BTreeSet::new();
    for entry in sts
        .metadata
        .managed_fields
        .iter()
        .flatten()
        .filter(|e| e.subresource.is_none())
    {
        let Some(fields) = entry
            .fields_v1
            .as_ref()
            .and_then(|fields| {
                fields
                    .0
                    .pointer("/f:spec/f:template/f:metadata/f:annotations")
            })
            .and_then(|fields| fields.as_object())
        else {
            continue;
        };
        let owners = if entry.manager.as_deref() == Some("rustfs-operator")
            && entry.operation.as_deref() == Some("Apply")
        {
            &mut operator
        } else {
            &mut others
        };
        owners.extend(fields.keys().filter_map(|key| key.strip_prefix("f:")));
    }
    (operator, others)
}

pub(crate) fn uses_unpartitioned_rolling_update(
    strategy: Option<&v1::StatefulSetUpdateStrategy>,
) -> bool {
    let strategy_type = strategy
        .and_then(|strategy| strategy.type_.as_deref())
        .unwrap_or("RollingUpdate");
    let partition = strategy
        .and_then(|strategy| strategy.rolling_update.as_ref())
        .and_then(|rolling_update| rolling_update.partition)
        .unwrap_or(0);

    strategy_type == "RollingUpdate" && partition == 0
}

fn readiness_probes_equal(
    existing: Option<&corev1::Probe>,
    desired: Option<&corev1::Probe>,
) -> bool {
    let (existing, desired) = match (existing, desired) {
        (Some(existing), Some(desired)) => (existing, desired),
        (None, None) => return true,
        _ => return false,
    };
    let http_equal = match (existing.http_get.as_ref(), desired.http_get.as_ref()) {
        (Some(existing), Some(desired)) => {
            existing.path.as_deref().unwrap_or("/") == desired.path.as_deref().unwrap_or("/")
                && existing.port == desired.port
                && existing.scheme.as_deref().unwrap_or("HTTP")
                    == desired.scheme.as_deref().unwrap_or("HTTP")
        }
        (None, None) => true,
        _ => false,
    };
    let timing_values = |probe: &corev1::Probe| {
        [
            probe.initial_delay_seconds.unwrap_or(0),
            probe.timeout_seconds.unwrap_or(1),
            probe.period_seconds.unwrap_or(10),
            probe.failure_threshold.unwrap_or(3),
            probe.success_threshold.unwrap_or(1),
        ]
    };

    // External managers can add HTTP headers or a host without changing the
    // endpoint and timing fields that the Operator owns.
    timing_values(existing) == timing_values(desired)
        && http_equal
        && existing.exec == desired.exec
        && existing.grpc == desired.grpc
        && existing.tcp_socket == desired.tcp_socket
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ImageUnverifiableReason {
    CustomRepository,
    DigestQualified,
    MissingTag,
    MutableTag,
    UnknownTag,
}

impl ImageUnverifiableReason {
    fn description(self) -> &'static str {
        match self {
            Self::CustomRepository => "reference from a custom repository",
            Self::DigestQualified => {
                "digest-qualified reference (Kubernetes pulls by digest, not tag)"
            }
            Self::MissingTag => "reference without an explicit version tag",
            Self::MutableTag => "mutable 'latest' tag",
            Self::UnknownTag => "unrecognized version tag",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RustfsImageSeccompCompatibility<'a> {
    KnownCompatible,
    KnownIncompatible { tag: &'a str },
    Unverifiable { reason: ImageUnverifiableReason },
}

fn split_image_repository_and_tag(reference: &str) -> (&str, Option<&str>) {
    let last_path_separator = reference.rfind('/').map_or(0, |index| index + 1);
    let tag_separator = reference
        .rfind(':')
        .filter(|index| *index >= last_path_separator);

    match tag_separator {
        Some(index) => (&reference[..index], Some(&reference[index + 1..])),
        None => (reference, None),
    }
}

fn is_official_rustfs_repository(repository: &str) -> bool {
    matches!(
        repository,
        "rustfs/rustfs"
            | "docker.io/rustfs/rustfs"
            | "index.docker.io/rustfs/rustfs"
            | "registry-1.docker.io/rustfs/rustfs"
            | "ghcr.io/rustfs/rustfs"
            | "quay.io/rustfs/rustfs"
    )
}

fn parse_canonical_u32(part: &str) -> Option<u32> {
    let value = part.parse::<u32>().ok()?;
    (part == value.to_string()).then_some(value)
}

fn is_known_compatible_release_tag(tag: &str) -> bool {
    let (release, suffix) = tag
        .split_once('-')
        .map_or((tag, None), |(release, suffix)| (release, Some(suffix)));
    let mut components = release.split('.');
    let version = match (
        components.next().and_then(parse_canonical_u32),
        components.next().and_then(parse_canonical_u32),
        components.next().and_then(parse_canonical_u32),
        components.next(),
    ) {
        (Some(major), Some(minor), Some(patch), None) => (major, minor, patch),
        _ => return false,
    };

    if suffix.is_some_and(|suffix| suffix != "glibc") {
        return false;
    }

    version >= (1, 0, 0)
}

fn classify_rustfs_image_for_seccomp(image: &str) -> RustfsImageSeccompCompatibility<'_> {
    let image = image.trim();
    let (tagged_reference, digest) = image
        .split_once('@')
        .map_or((image, None), |(reference, digest)| {
            (reference, Some(digest))
        });
    let (repository, tag) = split_image_repository_and_tag(tagged_reference);
    if !is_official_rustfs_repository(repository) {
        return RustfsImageSeccompCompatibility::Unverifiable {
            reason: ImageUnverifiableReason::CustomRepository,
        };
    }

    if digest.is_some() {
        return RustfsImageSeccompCompatibility::Unverifiable {
            reason: ImageUnverifiableReason::DigestQualified,
        };
    }

    let Some(tag) = tag else {
        return RustfsImageSeccompCompatibility::Unverifiable {
            reason: ImageUnverifiableReason::MissingTag,
        };
    };
    if tag == "latest" {
        return RustfsImageSeccompCompatibility::Unverifiable {
            reason: ImageUnverifiableReason::MutableTag,
        };
    }

    let tag = tag.strip_prefix('v').unwrap_or(tag);
    if tag.starts_with("1.0.0-alpha.") {
        return RustfsImageSeccompCompatibility::KnownIncompatible { tag };
    }

    if let Some(beta) = tag.strip_prefix("1.0.0-beta.") {
        let (number, suffix) = beta
            .split_once('-')
            .map_or((beta, None), |(number, suffix)| (number, Some(suffix)));
        if let Some(beta) = parse_canonical_u32(number)
            && (beta <= LAST_TOKIO_IO_URING_BETA || suffix.is_none_or(|suffix| suffix == "glibc"))
        {
            return if beta <= LAST_TOKIO_IO_URING_BETA {
                RustfsImageSeccompCompatibility::KnownIncompatible { tag }
            } else {
                RustfsImageSeccompCompatibility::KnownCompatible
            };
        }
    }

    if is_known_compatible_release_tag(tag) {
        RustfsImageSeccompCompatibility::KnownCompatible
    } else {
        RustfsImageSeccompCompatibility::Unverifiable {
            reason: ImageUnverifiableReason::UnknownTag,
        }
    }
}

fn validate_declared_security_profile_shape<'a>(
    field_path: &str,
    type_: &str,
    localhost_profile: Option<&'a str>,
) -> Result<Option<&'a str>, String> {
    if !matches!(type_, "RuntimeDefault" | "Localhost" | "Unconfined") {
        return Err(format!(
            "{field_path}.type must be RuntimeDefault, Localhost, or Unconfined; got '{type_}'"
        ));
    }

    match (type_, localhost_profile) {
        ("Localhost", Some(profile)) => Ok(Some(profile)),
        ("Localhost", None) => Err(format!(
            "{field_path}.localhostProfile must be nonblank when type is Localhost"
        )),
        (_, Some(_)) => Err(format!(
            "{field_path}.localhostProfile must be omitted when type is {type_}"
        )),
        _ => Ok(None),
    }
}

fn validate_declared_seccomp_profile(
    field_path: &str,
    type_: &str,
    localhost_profile: Option<&str>,
) -> Result<(), String> {
    let Some(profile) =
        validate_declared_security_profile_shape(field_path, type_, localhost_profile)?
    else {
        return Ok(());
    };

    if profile.trim().is_empty() {
        return Err(format!(
            "{field_path}.localhostProfile must be nonblank when type is Localhost"
        ));
    }
    // Match kube-apiserver's validateLocalDescendingPath checks.
    if profile.starts_with('/') {
        return Err(format!(
            "{field_path}.localhostProfile must be a relative path"
        ));
    }
    if profile.split('/').any(|component| component == "..") {
        return Err(format!(
            "{field_path}.localhostProfile must not contain '..'"
        ));
    }

    Ok(())
}

fn validate_declared_app_armor_profile(
    field_path: &str,
    type_: &str,
    localhost_profile: Option<&str>,
) -> Result<(), String> {
    let Some(profile) =
        validate_declared_security_profile_shape(field_path, type_, localhost_profile)?
    else {
        return Ok(());
    };

    if profile.trim() != profile {
        return Err(format!(
            "{field_path}.localhostProfile must not be padded with whitespace"
        ));
    }
    if profile.is_empty() {
        return Err(format!(
            "{field_path}.localhostProfile must be nonblank when type is Localhost"
        ));
    }
    if profile.len() > MAX_APP_ARMOR_LOCALHOST_PROFILE_LENGTH {
        return Err(format!(
            "{field_path}.localhostProfile must be at most {MAX_APP_ARMOR_LOCALHOST_PROFILE_LENGTH} bytes"
        ));
    }

    Ok(())
}

fn validate_kubernetes_id(field_path: &str, value: Option<i64>) -> Result<(), String> {
    if value.is_some_and(|value| !(0..=MAX_KUBERNETES_ID).contains(&value)) {
        return Err(format!(
            "{field_path} must be between 0 and {MAX_KUBERNETES_ID}, inclusive"
        ));
    }

    Ok(())
}

fn validate_declared_security_context_ids(
    pod_field_path: &str,
    pod: Option<&PodSecurityContextOverride>,
    container_field_path: &str,
    container: Option<&corev1::SecurityContext>,
) -> Result<(), String> {
    validate_kubernetes_id(
        &format!("{pod_field_path}.runAsUser"),
        pod.and_then(|context| context.run_as_user),
    )?;
    validate_kubernetes_id(
        &format!("{pod_field_path}.runAsGroup"),
        pod.and_then(|context| context.run_as_group),
    )?;
    validate_kubernetes_id(
        &format!("{pod_field_path}.fsGroup"),
        pod.and_then(|context| context.fs_group),
    )?;
    validate_kubernetes_id(
        &format!("{container_field_path}.runAsUser"),
        container.and_then(|context| context.run_as_user),
    )?;
    validate_kubernetes_id(
        &format!("{container_field_path}.runAsGroup"),
        container.and_then(|context| context.run_as_group),
    )?;

    Ok(())
}

fn apply_pod_security_context_override(
    context: &mut corev1::PodSecurityContext,
    overrides: &PodSecurityContextOverride,
) {
    context.run_as_user = overrides.run_as_user.or(context.run_as_user);
    context.run_as_group = overrides.run_as_group.or(context.run_as_group);
    context.fs_group = overrides.fs_group.or(context.fs_group);
    context.run_as_non_root = overrides.run_as_non_root.or(context.run_as_non_root);
    context.seccomp_profile = overrides
        .seccomp_profile
        .clone()
        .or_else(|| context.seccomp_profile.clone());
}

fn explicit_pod_run_as_non_root(
    tenant: Option<&PodSecurityContextOverride>,
    pool: Option<&PodSecurityContextOverride>,
    tenant_delegates: bool,
    pool_delegates: bool,
) -> Option<bool> {
    let mut explicit = None;
    for (overrides, delegates) in [(tenant, tenant_delegates), (pool, pool_delegates)] {
        let Some(overrides) = overrides else {
            continue;
        };
        if delegates {
            explicit = None;
        } else if overrides.run_as_non_root.is_some() {
            explicit = overrides.run_as_non_root;
        }
    }
    explicit
}

struct EffectivePodSecurityContext {
    context: corev1::PodSecurityContext,
    operator_defaults_delegated: bool,
}

fn default_pod_security_context() -> corev1::PodSecurityContext {
    corev1::PodSecurityContext {
        run_as_user: Some(DEFAULT_RUN_AS_USER),
        run_as_group: Some(DEFAULT_RUN_AS_GROUP),
        fs_group: Some(DEFAULT_FS_GROUP),
        fs_group_change_policy: Some("OnRootMismatch".to_string()),
        run_as_non_root: Some(true),
        seccomp_profile: Some(corev1::SeccompProfile {
            type_: "RuntimeDefault".to_string(),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn platform_delegated_pod_security_context() -> corev1::PodSecurityContext {
    corev1::PodSecurityContext {
        // Match MinIO: retain the volume ownership optimization without constraining
        // the UID/GID values assigned by an OpenShift SCC.
        fs_group_change_policy: Some("OnRootMismatch".to_string()),
        ..Default::default()
    }
}

fn effective_pod_security_context(
    tenant: Option<&PodSecurityContextOverride>,
    pool: Option<&PodSecurityContextOverride>,
    tenant_delegates: bool,
    pool_delegates: bool,
) -> EffectivePodSecurityContext {
    let explicit_run_as_non_root =
        explicit_pod_run_as_non_root(tenant, pool, tenant_delegates, pool_delegates);
    let mut context = default_pod_security_context();
    let mut operator_defaults_delegated = false;

    for (overrides, delegates) in [(tenant, tenant_delegates), (pool, pool_delegates)] {
        let Some(overrides) = overrides else {
            continue;
        };
        if delegates {
            context = platform_delegated_pod_security_context();
            operator_defaults_delegated = true;
        } else {
            apply_pod_security_context_override(&mut context, overrides);
        }
    }

    // An exact empty pair is a platform delegation signal. Do not materialize the secure
    // default again unless a later non-empty override supplies an identity.
    if context.run_as_user.is_some() || explicit_run_as_non_root.is_some() {
        context.run_as_non_root = Some(effective_run_as_non_root(
            context.run_as_user,
            explicit_run_as_non_root,
        ));
    }

    EffectivePodSecurityContext {
        context,
        // A later partial override only fills its declared fields; every field erased by
        // the empty-object barrier remains delegated to platform admission.
        operator_defaults_delegated,
    }
}

fn merge_container_security_context(
    context: &mut corev1::SecurityContext,
    overrides: &corev1::SecurityContext,
) {
    context.merge_from(overrides.clone());

    // These tagged profile objects are atomic Kubernetes values. Deep-merging them can retain
    // localhostProfile after changing type from Localhost to RuntimeDefault, which is invalid.
    if overrides.seccomp_profile.is_some() {
        context
            .seccomp_profile
            .clone_from(&overrides.seccomp_profile);
    }
    if overrides.app_armor_profile.is_some() {
        context
            .app_armor_profile
            .clone_from(&overrides.app_armor_profile);
    }
}

fn effective_container_security_context(
    tenant: Option<&corev1::SecurityContext>,
    pool: Option<&corev1::SecurityContext>,
    explicit_pod_run_as_non_root: Option<bool>,
    tenant_delegates: bool,
    pool_delegates: bool,
) -> corev1::SecurityContext {
    let mut explicit_container_run_as_non_root = None;
    let mut context = corev1::SecurityContext {
        allow_privilege_escalation: Some(false),
        capabilities: Some(corev1::Capabilities {
            drop: Some(vec!["ALL".to_string()]),
            ..Default::default()
        }),
        ..Default::default()
    };

    for (overrides, delegates) in [(tenant, tenant_delegates), (pool, pool_delegates)] {
        let Some(overrides) = overrides else {
            continue;
        };
        if delegates {
            context = corev1::SecurityContext::default();
            explicit_container_run_as_non_root = None;
        } else {
            merge_container_security_context(&mut context, overrides);
            if overrides.run_as_non_root.is_some() {
                explicit_container_run_as_non_root = overrides.run_as_non_root;
            }
        }
    }

    // A container UID overrides the Pod UID. When neither the container nor Pod explicitly
    // chooses runAsNonRoot, materialize the matching container value so the Pod default does not
    // turn an intentional UID 0 override into the contradictory UID 0 + runAsNonRoot=true pair.
    if context.run_as_user.is_some()
        && explicit_container_run_as_non_root.is_none()
        && explicit_pod_run_as_non_root.is_none()
    {
        context.run_as_non_root = Some(effective_run_as_non_root(context.run_as_user, None));
    }

    context
}

struct EffectiveWorkloadSecurityContext {
    pod: corev1::PodSecurityContext,
    container: corev1::SecurityContext,
    pod_operator_defaults_delegated: bool,
}

fn effective_workload_security_context(
    tenant_pod: Option<&PodSecurityContextOverride>,
    pool_pod: Option<&PodSecurityContextOverride>,
    tenant_container: Option<&corev1::SecurityContext>,
    pool_container: Option<&corev1::SecurityContext>,
) -> EffectiveWorkloadSecurityContext {
    // Require the MinIO/OpenShift pair at the same scope. A lone empty object can be left behind
    // by legacy field-based clients and must retain the historical Operator-default behavior.
    let tenant_delegates =
        security_context_pair_delegates_to_platform(tenant_pod, tenant_container);
    let pool_delegates = security_context_pair_delegates_to_platform(pool_pod, pool_container);
    let explicit_pod_run_as_non_root =
        explicit_pod_run_as_non_root(tenant_pod, pool_pod, tenant_delegates, pool_delegates);
    let effective_pod =
        effective_pod_security_context(tenant_pod, pool_pod, tenant_delegates, pool_delegates);
    EffectiveWorkloadSecurityContext {
        pod: effective_pod.context,
        container: effective_container_security_context(
            tenant_container,
            pool_container,
            explicit_pod_run_as_non_root,
            tenant_delegates,
            pool_delegates,
        ),
        pod_operator_defaults_delegated: effective_pod.operator_defaults_delegated,
    }
}

fn effective_host_users(explicit: Option<bool>, platform_delegated: bool) -> Option<bool> {
    explicit.or_else(|| platform_delegated.then_some(false))
}

const TLS_OPERATOR_MANAGED_ENV_VARS: &[&str] = &[
    "RUSTFS_VOLUMES",
    "RUSTFS_TLS_PATH",
    "RUSTFS_TRUST_SYSTEM_CA",
    "RUSTFS_TRUST_LEAF_CERT_AS_CA",
    "RUSTFS_SERVER_MTLS_ENABLE",
];

fn is_tls_operator_managed_env_var(name: &str) -> bool {
    TLS_OPERATOR_MANAGED_ENV_VARS.contains(&name)
}

fn is_kms_operator_managed_env_var(name: &str) -> bool {
    name.starts_with("RUSTFS_KMS_")
}

fn volume_claim_template_name(shard: i32) -> String {
    format!("{VOLUME_CLAIM_TEMPLATE_PREFIX}-{shard}")
}

const MAX_QUANTITY_NANOUNITS: i128 = (i64::MAX as i128) * 1_000_000_000;

// Kubernetes compares Quantity values as fixed-point numbers, rounds sub-nanounit
// precision away from zero, and caps magnitudes at i64::MAX. Keep the comparison
// exact instead of routing through floating point, which loses precision for large PVCs.
fn multiply_decimal_digits(digits: &str, multiplier: u64) -> Option<String> {
    let mut result = Vec::with_capacity(digits.len().saturating_add(19));
    let mut carry = 0_u128;

    for byte in digits.bytes().rev() {
        let digit = byte.checked_sub(b'0')?;
        if digit > 9 {
            return None;
        }
        let product = u128::from(digit) * u128::from(multiplier) + carry;
        result.push(b'0' + (product % 10) as u8);
        carry = product / 10;
    }

    while carry > 0 {
        result.push(b'0' + (carry % 10) as u8);
        carry /= 10;
    }

    result.reverse();
    String::from_utf8(result).ok()
}

fn scale_quantity_to_nanounits(digits: &str, exponent: i32) -> Option<i128> {
    let max_digits = MAX_QUANTITY_NANOUNITS.to_string().len();

    if exponent >= 0 {
        let zero_count = usize::try_from(exponent).ok()?;
        let scaled_len = digits.len().checked_add(zero_count)?;
        if scaled_len > max_digits {
            return Some(MAX_QUANTITY_NANOUNITS);
        }

        let mut scaled = String::with_capacity(scaled_len);
        scaled.push_str(digits);
        scaled.extend(std::iter::repeat_n('0', zero_count));
        return scaled
            .parse::<i128>()
            .ok()
            .map(|value| value.min(MAX_QUANTITY_NANOUNITS));
    }

    let divisor_digits = usize::try_from(exponent.checked_neg()?).ok()?;
    let (whole, fraction) = if divisor_digits >= digits.len() {
        ("0", digits)
    } else {
        digits.split_at(digits.len() - divisor_digits)
    };

    if whole.len() > max_digits {
        return Some(MAX_QUANTITY_NANOUNITS);
    }

    let mut rounded = whole.parse::<i128>().ok()?;
    if fraction.bytes().any(|byte| byte != b'0') {
        rounded = rounded.checked_add(1)?;
    }
    Some(rounded.min(MAX_QUANTITY_NANOUNITS))
}

fn parse_quantity_nanounits(quantity: &Quantity) -> Option<i128> {
    let (negative, unsigned) = match quantity.0.as_str() {
        value if value.starts_with('-') => (true, &value[1..]),
        value if value.starts_with('+') => (false, &value[1..]),
        value => (false, value),
    };
    let number_end = unsigned
        .find(|character: char| !character.is_ascii_digit() && character != '.')
        .unwrap_or(unsigned.len());
    let (number, suffix) = unsigned.split_at(number_end);
    let (whole, fraction) = match number.split_once('.') {
        Some((whole, fraction)) if !fraction.contains('.') => (whole, fraction),
        None => (number, ""),
        _ => return None,
    };
    if whole.is_empty() && fraction.is_empty() {
        return None;
    }

    let mut digits = String::with_capacity(whole.len().saturating_add(fraction.len()));
    digits.push_str(whole);
    digits.push_str(fraction);
    if !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let digits = digits.trim_start_matches('0');

    let (multiplier, suffix_exponent) = match suffix {
        "" => (1, 0),
        "n" => (1, -9),
        "u" => (1, -6),
        "m" => (1, -3),
        "k" => (1, 3),
        "M" => (1, 6),
        "G" => (1, 9),
        "T" => (1, 12),
        "P" => (1, 15),
        "E" => (1, 18),
        "Ki" => (1 << 10, 0),
        "Mi" => (1 << 20, 0),
        "Gi" => (1 << 30, 0),
        "Ti" => (1 << 40, 0),
        "Pi" => (1 << 50, 0),
        "Ei" => (1 << 60, 0),
        value if value.starts_with('e') || value.starts_with('E') => {
            (1, value[1..].parse::<i32>().ok()?)
        }
        _ => return None,
    };
    let fraction_digits = i32::try_from(fraction.len()).ok()?;
    let exponent = suffix_exponent
        .checked_add(9)?
        .checked_sub(fraction_digits)?;
    if digits.is_empty() {
        return Some(0);
    }
    let digits = multiply_decimal_digits(digits, multiplier)?;
    let magnitude = scale_quantity_to_nanounits(&digits, exponent)?;

    Some(if negative { -magnitude } else { magnitude })
}

fn quantities_semantically_equal(existing: Option<&Quantity>, desired: Option<&Quantity>) -> bool {
    match (existing, desired) {
        (Some(existing), Some(desired)) => match (
            parse_quantity_nanounits(existing),
            parse_quantity_nanounits(desired),
        ) {
            (Some(existing), Some(desired)) => existing == desired,
            _ => existing == desired,
        },
        _ => existing == desired,
    }
}

fn container_env_values<'a>(container: &'a corev1::Container, name: &str) -> Vec<&'a str> {
    container
        .env
        .as_ref()
        .map(|env| {
            env.iter()
                .filter(|var| var.name == name)
                .filter_map(|var| var.value.as_deref())
                .collect()
        })
        .unwrap_or_default()
}

fn local_kms_key_dir_env_values(container: &corev1::Container) -> Vec<&str> {
    let mut values = container_env_values(container, LOCAL_KMS_KEY_DIR_ENV);
    values.extend(container_env_values(container, LOCAL_KMS_LOCAL_KEY_DIR_ENV));
    values
}

fn first_container(spec: &v1::StatefulSetSpec) -> Option<&corev1::Container> {
    spec.template.spec.as_ref()?.containers.first()
}

fn stateful_name(tenant: &Tenant, pool: &Pool) -> String {
    format!("{}-{}", tenant.name(), pool.name)
}

fn normalize_absolute_mount_path(path: &str) -> Option<PathBuf> {
    let path = Path::new(path);
    if !path.is_absolute() {
        return None;
    }

    let mut normalized = PathBuf::from("/");
    for component in path.components() {
        match component {
            Component::RootDir | Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            Component::Normal(part) => normalized.push(part),
            Component::Prefix(_) => return None,
        }
    }
    Some(normalized)
}

fn mount_paths_overlap(left: &Path, right: &Path) -> bool {
    left.starts_with(right) || right.starts_with(left)
}

impl Tenant {
    pub(crate) fn validate_additional_volumes(&self) -> Result<(), types::error::Error> {
        let invalid = |message| types::error::Error::InvalidAdditionalVolumeSpec {
            name: self.name(),
            message,
        };

        let mut volume_names = BTreeSet::new();
        for volume in &self.spec.additional_volumes {
            if volume.name.trim().is_empty() {
                return Err(invalid(
                    "spec.additionalVolumes[].name must not be blank".to_string(),
                ));
            }
            if !volume_names.insert(volume.name.as_str()) {
                return Err(invalid(format!(
                    "spec.additionalVolumes contains duplicate volume name '{}'",
                    volume.name
                )));
            }
        }

        let mut mount_paths = BTreeSet::new();
        for mount in &self.spec.additional_volume_mounts {
            let Some(normalized_mount_path) = normalize_absolute_mount_path(&mount.mount_path)
            else {
                return Err(invalid(format!(
                    "spec.additionalVolumeMounts mountPath '{}' must be absolute",
                    mount.mount_path
                )));
            };
            if Path::new(&mount.mount_path)
                .components()
                .any(|component| component == Component::ParentDir)
            {
                return Err(invalid(format!(
                    "spec.additionalVolumeMounts mountPath '{}' must not contain '..' path components",
                    mount.mount_path
                )));
            }
            if !mount_paths.insert(normalized_mount_path) {
                return Err(invalid(format!(
                    "spec.additionalVolumeMounts contains duplicate or equivalent mountPath '{}'",
                    mount.mount_path
                )));
            }
            if !volume_names.contains(mount.name.as_str()) {
                return Err(invalid(format!(
                    "spec.additionalVolumeMounts mountPath '{}' references volume '{}', which is not declared in spec.additionalVolumes",
                    mount.mount_path, mount.name
                )));
            }
        }

        let mut managed_volume_names = BTreeSet::new();
        let mut managed_mount_paths = BTreeSet::new();
        for pool in &self.spec.pools {
            for shard in 0..pool.persistence.volumes_per_server {
                managed_volume_names.insert(volume_claim_template_name(shard));
                let mount_path = data_volume_mount_path(pool.persistence.path.as_deref(), shard);
                if let Some(mount_path) = normalize_absolute_mount_path(&mount_path) {
                    managed_mount_paths.insert(mount_path);
                }
            }
        }

        if let Some(logging) = &self.spec.logging
            && logging.mode != crate::types::v1alpha1::logging::LoggingMode::Stdout
        {
            managed_volume_names.insert("logs".to_string());
            let mount_path = logging.mount_path.as_deref().unwrap_or("/logs");
            if let Some(mount_path) = normalize_absolute_mount_path(mount_path) {
                managed_mount_paths.insert(mount_path);
            }
        }

        if self
            .spec
            .oidc
            .as_ref()
            .is_some_and(|oidc| oidc.extra_ca_cert_secret_ref.is_some())
        {
            managed_volume_names.insert(OIDC_EXTRA_CA_VOLUME.to_string());
            managed_mount_paths.insert(PathBuf::from(OIDC_EXTRA_CA_MOUNT_PATH));
        }

        if let Some(tls) = &self.spec.tls
            && tls.is_enabled()
        {
            managed_volume_names.insert(TLS_SERVER_VOLUME_NAME.to_string());
            if let Some(mount_path) = normalize_absolute_mount_path(&tls.mount_path) {
                managed_mount_paths.insert(mount_path);
            }
        }

        for volume_name in volume_names {
            if managed_volume_names.contains(volume_name) {
                return Err(invalid(format!(
                    "spec.additionalVolumes volume name '{}' conflicts with an operator-managed volume",
                    volume_name
                )));
            }
        }
        for mount_path in mount_paths {
            if let Some(managed_mount_path) = managed_mount_paths
                .iter()
                .find(|managed_mount_path| mount_paths_overlap(&mount_path, managed_mount_path))
            {
                return Err(invalid(format!(
                    "spec.additionalVolumeMounts mountPath '{}' overlaps operator-managed mount '{}'",
                    mount_path.display(),
                    managed_mount_path.display()
                )));
            }
        }

        Ok(())
    }

    fn validate_declared_workload_security_contexts(&self) -> Result<(), types::error::Error> {
        let invalid_profile = |message| types::error::Error::InvalidWorkloadSecurityProfile {
            name: self.name(),
            message,
        };
        let validate_seccomp = |field_path: &str, type_: &str, localhost_profile: Option<&str>| {
            validate_declared_seccomp_profile(field_path, type_, localhost_profile)
                .map_err(invalid_profile)
        };
        let validate_app_armor =
            |field_path: &str, type_: &str, localhost_profile: Option<&str>| {
                validate_declared_app_armor_profile(field_path, type_, localhost_profile).map_err(
                    |message| types::error::Error::InvalidWorkloadSecurityProfile {
                        name: self.name(),
                        message,
                    },
                )
            };

        validate_declared_security_context_ids(
            "spec.securityContext",
            self.spec.security_context.as_ref(),
            "spec.containerSecurityContext",
            self.spec.container_security_context.as_ref(),
        )
        .map_err(invalid_profile)?;

        if let Some(profile) = self
            .spec
            .security_context
            .as_ref()
            .and_then(|context| context.seccomp_profile.as_ref())
        {
            validate_seccomp(
                "spec.securityContext.seccompProfile",
                &profile.type_,
                profile.localhost_profile.as_deref(),
            )?;
        }

        if let Some(context) = self.spec.container_security_context.as_ref() {
            if let Some(profile) = context.seccomp_profile.as_ref() {
                validate_seccomp(
                    "spec.containerSecurityContext.seccompProfile",
                    &profile.type_,
                    profile.localhost_profile.as_deref(),
                )?;
            }
            if let Some(profile) = context.app_armor_profile.as_ref() {
                validate_app_armor(
                    "spec.containerSecurityContext.appArmorProfile",
                    &profile.type_,
                    profile.localhost_profile.as_deref(),
                )?;
            }
        }

        for pool in &self.spec.pools {
            validate_declared_security_context_ids(
                &format!("spec.pools[name={}].securityContext", pool.name),
                pool.security_context.as_ref(),
                &format!("spec.pools[name={}].containerSecurityContext", pool.name),
                pool.container_security_context.as_ref(),
            )
            .map_err(invalid_profile)?;

            if let Some(profile) = pool
                .security_context
                .as_ref()
                .and_then(|context| context.seccomp_profile.as_ref())
            {
                validate_seccomp(
                    &format!(
                        "spec.pools[name={}].securityContext.seccompProfile",
                        pool.name
                    ),
                    &profile.type_,
                    profile.localhost_profile.as_deref(),
                )?;
            }

            if let Some(context) = pool.container_security_context.as_ref() {
                if let Some(profile) = context.seccomp_profile.as_ref() {
                    validate_seccomp(
                        &format!(
                            "spec.pools[name={}].containerSecurityContext.seccompProfile",
                            pool.name
                        ),
                        &profile.type_,
                        profile.localhost_profile.as_deref(),
                    )?;
                }
                if let Some(profile) = context.app_armor_profile.as_ref() {
                    validate_app_armor(
                        &format!(
                            "spec.pools[name={}].containerSecurityContext.appArmorProfile",
                            pool.name
                        ),
                        &profile.type_,
                        profile.localhost_profile.as_deref(),
                    )?;
                }
            }
        }

        Ok(())
    }

    fn validate_effective_workload_identity(
        &self,
        pool: &Pool,
        security: &EffectiveWorkloadSecurityContext,
    ) -> Result<(), types::error::Error> {
        let effective_run_as_user = security.container.run_as_user.or(security.pod.run_as_user);
        let effective_run_as_non_root = security
            .container
            .run_as_non_root
            .or(security.pod.run_as_non_root);

        if effective_run_as_user == Some(0) {
            if effective_run_as_non_root == Some(true) {
                return Err(types::error::Error::InvalidWorkloadSecurityProfile {
                    name: self.name(),
                    message: format!(
                        "pool '{}' resolves runAsUser to UID 0 while runAsNonRoot is explicitly true; use a non-zero UID or explicitly set the effective runAsNonRoot value to false",
                        pool.name
                    ),
                });
            }

            tracing::warn!(
                tenant = %self.name(),
                pool = %pool.name,
                run_as_user = 0,
                "RustFS workload is configured to run as root; migrate runAsUser to a non-zero UID"
            );
        }

        Ok(())
    }

    pub fn validate_workload_security_compatibility(&self) -> Result<(), types::error::Error> {
        self.validate_declared_workload_security_contexts()?;

        let image = super::helper::get_rustfs_image_or_default(self.spec.image.as_ref());
        let image_compatibility = classify_rustfs_image_for_seccomp(&image);

        for pool in &self.spec.pools {
            let security = effective_workload_security_context(
                self.spec.security_context.as_ref(),
                pool.security_context.as_ref(),
                self.spec.container_security_context.as_ref(),
                pool.container_security_context.as_ref(),
            );
            self.validate_effective_workload_identity(pool, &security)?;

            let seccomp_type = security
                .container
                .seccomp_profile
                .as_ref()
                .or(security.pod.seccomp_profile.as_ref())
                .map(|profile| profile.type_.as_str());

            // OpenShift restricted SCCs can inject runtime/default after admission. Preserve
            // the image compatibility gate when an empty Pod securityContext delegates the
            // profile, even though the pre-admission StatefulSet has no explicit profile.
            let platform_may_inject_runtime_default =
                security.pod_operator_defaults_delegated && seccomp_type.is_none();
            if seccomp_type != Some("RuntimeDefault") && !platform_may_inject_runtime_default {
                continue;
            }

            match image_compatibility {
                RustfsImageSeccompCompatibility::KnownCompatible => {}
                RustfsImageSeccompCompatibility::KnownIncompatible { tag } => {
                    return Err(types::error::Error::WorkloadSecurityIncompatible {
                        name: self.name(),
                        message: format!(
                            "image '{image}' ({tag}) enables Tokio io_uring and cannot run with RuntimeDefault seccomp; upgrade to a RustFS build containing rustfs/rustfs#4364 before reconciling pool '{}', or configure a compatible Localhost seccomp profile",
                            pool.name
                        ),
                    });
                }
                RustfsImageSeccompCompatibility::Unverifiable { reason } => {
                    let image_acknowledged = self
                        .metadata
                        .annotations
                        .as_ref()
                        .and_then(|annotations| {
                            annotations.get(RUNTIME_DEFAULT_IMAGE_ACK_ANNOTATION)
                        })
                        .is_some_and(|acknowledged_image| acknowledged_image == &image);
                    if !image_acknowledged {
                        return Err(types::error::Error::WorkloadSecurityIncompatible {
                            name: self.name(),
                            message: format!(
                                "image '{image}' uses a {} and its seccomp compatibility cannot be verified for RuntimeDefault in pool '{}'; pin a verified RustFS 1.0.0 or later release tag, or verify the image and set metadata.annotations['{RUNTIME_DEFAULT_IMAGE_ACK_ANNOTATION}'] to the exact current resolved image reference; mutable references can change without changing the annotation, so a digest-qualified reference is strongly recommended",
                                reason.description(),
                                pool.name
                            ),
                        });
                    }
                }
            }
        }

        Ok(())
    }

    pub(crate) fn rustfs_pool_volume_spec(
        &self,
        pool: &Pool,
        scheme: &str,
        namespace: &str,
        cluster_domain: &str,
    ) -> String {
        let tenant_name = self.name();
        let headless_service = self.headless_service_name();
        let base_path = pool
            .persistence
            .path
            .as_deref()
            .unwrap_or(DEFAULT_PERSISTENCE_PATH);
        let base_path = base_path.trim_end_matches('/');

        if self.spec.pools.len() == 1 && pool.is_single_node_single_disk() {
            return format!("{base_path}/rustfs0");
        }

        let pod_name = format!("{tenant_name}-{}-{{0...{}}}", pool.name, pool.servers - 1);
        let peer_host =
            cluster_dns::pod_fqdn(&pod_name, &headless_service, namespace, cluster_domain);
        format!(
            "{scheme}://{peer_host}:9000{}/rustfs{{0...{}}}",
            base_path,
            pool.persistence.volumes_per_server - 1
        )
    }

    /// Constructs the RUSTFS_VOLUMES environment variable value
    /// Distributed and multi-pool tenants use peer DNS entries, while a single-pool
    /// single-node single-disk tenant uses its local data path.
    fn rustfs_volumes_env_value(
        &self,
        scheme: &str,
        cluster_domain: &str,
    ) -> Result<String, types::error::Error> {
        self.validate_pools()?;
        let namespace = self.namespace()?;
        let volume_specs = self
            .spec
            .pools
            .iter()
            .map(|pool| self.rustfs_pool_volume_spec(pool, scheme, &namespace, cluster_domain))
            .collect::<Vec<_>>();

        Ok(volume_specs.join(" "))
    }

    /// Configure logging based on tenant.spec.logging
    /// Returns (pod_volumes, volume_mounts) tuple
    fn configure_logging(
        &self,
    ) -> Result<(Vec<corev1::Volume>, Vec<corev1::VolumeMount>), types::error::Error> {
        use crate::types::v1alpha1::logging::{LoggingConfig, LoggingMode};

        let default_logging = LoggingConfig::default();
        let logging = self.spec.logging.as_ref().unwrap_or(&default_logging);
        let mount_path = logging.mount_path.as_deref().unwrap_or("/logs");

        match &logging.mode {
            LoggingMode::Stdout => {
                // Default: no volumes, logs to stdout
                // This is cloud-native best practice
                Ok((vec![], vec![]))
            }
            LoggingMode::EmptyDir => {
                // Create emptyDir volume for temporary logs
                let volume = corev1::Volume {
                    name: "logs".to_string(),
                    empty_dir: Some(corev1::EmptyDirVolumeSource::default()),
                    ..Default::default()
                };
                let mount = corev1::VolumeMount {
                    name: "logs".to_string(),
                    mount_path: mount_path.to_string(),
                    ..Default::default()
                };
                Ok((vec![volume], vec![mount]))
            }
            LoggingMode::Persistent => {
                // Persistent logs via PVC will be handled in volume_claim_templates
                // For now, we only mount it here
                let mount = corev1::VolumeMount {
                    name: "logs".to_string(),
                    mount_path: mount_path.to_string(),
                    ..Default::default()
                };
                Ok((vec![], vec![mount]))
            }
        }
    }

    /// Creates volume claim templates for a pool
    /// Returns a vector of PersistentVolumeClaim templates for StatefulSet
    fn volume_claim_templates(
        &self,
        pool: &Pool,
    ) -> Result<Vec<corev1::PersistentVolumeClaim>, types::error::Error> {
        // Get PVC spec or create default (ReadWriteOnce, 10Gi)
        let spec = pool
            .persistence
            .volume_claim_template
            .clone()
            .unwrap_or_else(|| {
                let mut resources = std::collections::BTreeMap::new();
                resources.insert(
                    "storage".to_string(),
                    k8s_openapi::apimachinery::pkg::api::resource::Quantity("10Gi".to_string()),
                );

                corev1::PersistentVolumeClaimSpec {
                    access_modes: Some(vec!["ReadWriteOnce".to_string()]),
                    resources: Some(corev1::VolumeResourceRequirements {
                        requests: Some(resources),
                        ..Default::default()
                    }),
                    ..Default::default()
                }
            });

        // Start with operator-managed labels (follows Kubernetes recommended labels)
        let mut labels = self.pool_labels(pool);

        // Merge with user-provided labels (user labels can override)
        if let Some(user_labels) = &pool.persistence.labels {
            labels.extend(user_labels.clone());
        }

        // Get annotations from persistence config
        let annotations = pool.persistence.annotations.clone();

        // Generate volume claim templates for each volume
        let templates: Vec<_> = (0..pool.persistence.volumes_per_server)
            .map(|i| corev1::PersistentVolumeClaim {
                metadata: metav1::ObjectMeta {
                    name: Some(volume_claim_template_name(i)),
                    labels: Some(labels.clone()),
                    annotations: annotations.clone(),
                    ..Default::default()
                },
                spec: Some(spec.clone()),
                ..Default::default()
            })
            .collect();

        // Add log PVC if persistent logging is enabled
        let mut all_templates = templates;
        if let Some(logging) = &self.spec.logging {
            use crate::types::v1alpha1::logging::LoggingMode;
            if logging.mode == LoggingMode::Persistent {
                let log_pvc = self.create_log_pvc(pool, logging)?;
                all_templates.push(log_pvc);
            }
        }

        Ok(all_templates)
    }

    /// Create PVC for persistent logging
    fn create_log_pvc(
        &self,
        pool: &Pool,
        logging: &crate::types::v1alpha1::logging::LoggingConfig,
    ) -> Result<corev1::PersistentVolumeClaim, types::error::Error> {
        let labels = self.pool_labels(pool);

        let storage_size = logging.storage_size.as_deref().unwrap_or("5Gi");

        let mut resources = std::collections::BTreeMap::new();
        resources.insert(
            "storage".to_string(),
            k8s_openapi::apimachinery::pkg::api::resource::Quantity(storage_size.to_string()),
        );

        let mut spec = corev1::PersistentVolumeClaimSpec {
            access_modes: Some(vec!["ReadWriteOnce".to_string()]),
            resources: Some(corev1::VolumeResourceRequirements {
                requests: Some(resources),
                ..Default::default()
            }),
            ..Default::default()
        };

        // Set storage class if specified
        if let Some(storage_class) = &logging.storage_class {
            spec.storage_class_name = Some(storage_class.clone());
        }

        Ok(corev1::PersistentVolumeClaim {
            metadata: metav1::ObjectMeta {
                name: Some("logs".to_string()),
                labels: Some(labels),
                ..Default::default()
            },
            spec: Some(spec),
            ..Default::default()
        })
    }

    /// Build KMS-related environment variables for `spec.encryption`.
    ///
    /// Matches RustFS server startup (`rustfs/src/init.rs` `build_local_kms_config` /
    /// `build_vault_kms_config`) and CLI env (`rustfs/src/config/cli.rs`): only the variables
    /// parsed into `Config` are set here.
    ///
    /// Returns `(env_vars, pod_volumes, volume_mounts)` — Local KMS uses the data PVC.
    fn configure_kms(
        &self,
        pool: &Pool,
    ) -> (
        Vec<corev1::EnvVar>,
        Vec<corev1::Volume>,
        Vec<corev1::VolumeMount>,
    ) {
        let Some(ref enc) = self.spec.encryption else {
            return (vec![], vec![], vec![]);
        };
        if !enc.enabled {
            return (vec![], vec![], vec![]);
        }

        let mut env = Vec::new();
        let volumes: Vec<corev1::Volume> = vec![];
        let mounts: Vec<corev1::VolumeMount> = vec![];

        env.push(corev1::EnvVar {
            name: "RUSTFS_KMS_ENABLE".to_owned(),
            value: Some("true".to_owned()),
            ..Default::default()
        });
        env.push(corev1::EnvVar {
            name: "RUSTFS_KMS_BACKEND".to_owned(),
            value: Some(enc.backend.to_string()),
            ..Default::default()
        });

        match enc.backend {
            KmsBackendType::Vault => {
                if let Some(ref vault) = enc.vault {
                    env.push(corev1::EnvVar {
                        name: "RUSTFS_KMS_VAULT_ADDRESS".to_owned(),
                        value: Some(vault.endpoint.clone()),
                        ..Default::default()
                    });
                }

                if let Some(ref secret_ref) = enc.kms_secret
                    && !secret_ref.name.is_empty()
                {
                    env.push(corev1::EnvVar {
                        name: "RUSTFS_KMS_VAULT_TOKEN".to_owned(),
                        value_from: Some(corev1::EnvVarSource {
                            secret_key_ref: Some(corev1::SecretKeySelector {
                                name: secret_ref.name.clone(),
                                key: "vault-token".to_string(),
                                optional: Some(false),
                            }),
                            ..Default::default()
                        }),
                        ..Default::default()
                    });
                }

                if let Some(ref id) = enc.default_key_id
                    && !id.is_empty()
                {
                    env.push(corev1::EnvVar {
                        name: "RUSTFS_KMS_DEFAULT_KEY_ID".to_owned(),
                        value: Some(id.clone()),
                        ..Default::default()
                    });
                }
            }
            KmsBackendType::Local => {
                let key_dir = enc
                    .local
                    .as_ref()
                    .and_then(|l| l.key_directory.as_deref())
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| {
                        default_local_kms_key_directory(pool.persistence.path.as_deref())
                    });

                env.push(corev1::EnvVar {
                    name: LOCAL_KMS_KEY_DIR_ENV.to_owned(),
                    value: Some(key_dir),
                    ..Default::default()
                });

                if let Some(selector) = enc
                    .local
                    .as_ref()
                    .and_then(|l| l.master_key_secret_ref.as_ref())
                {
                    env.push(corev1::EnvVar {
                        name: LOCAL_KMS_MASTER_KEY_ENV.to_owned(),
                        value_from: Some(corev1::EnvVarSource {
                            secret_key_ref: Some(corev1::SecretKeySelector {
                                name: selector.name.clone(),
                                key: selector.key.clone(),
                                optional: Some(false),
                            }),
                            ..Default::default()
                        }),
                        ..Default::default()
                    });
                }

                if enc
                    .local
                    .as_ref()
                    .is_some_and(|l| l.allow_insecure_dev_defaults)
                {
                    env.push(corev1::EnvVar {
                        name: KMS_ALLOW_INSECURE_DEV_DEFAULTS_ENV.to_owned(),
                        value: Some("true".to_owned()),
                        ..Default::default()
                    });
                }

                if let Some(ref id) = enc.default_key_id
                    && !id.is_empty()
                {
                    env.push(corev1::EnvVar {
                        name: "RUSTFS_KMS_DEFAULT_KEY_ID".to_owned(),
                        value: Some(id.clone()),
                        ..Default::default()
                    });
                }
            }
        }

        (env, volumes, mounts)
    }

    fn configure_oidc_extra_ca(
        &self,
    ) -> (
        Vec<corev1::EnvVar>,
        Vec<corev1::Volume>,
        Vec<corev1::VolumeMount>,
    ) {
        let Some(secret_ref) = self
            .spec
            .oidc
            .as_ref()
            .and_then(|oidc| oidc.extra_ca_cert_secret_ref.as_ref())
        else {
            return (Vec::new(), Vec::new(), Vec::new());
        };

        let env = vec![corev1::EnvVar {
            name: OIDC_EXTRA_CA_ENV.to_string(),
            value: Some(format!("{OIDC_EXTRA_CA_MOUNT_PATH}/{OIDC_EXTRA_CA_FILE}")),
            ..Default::default()
        }];
        let volumes = vec![corev1::Volume {
            name: OIDC_EXTRA_CA_VOLUME.to_string(),
            secret: Some(corev1::SecretVolumeSource {
                secret_name: Some(secret_ref.name.clone()),
                items: Some(vec![corev1::KeyToPath {
                    key: secret_ref.key.clone(),
                    path: OIDC_EXTRA_CA_FILE.to_string(),
                    ..Default::default()
                }]),
                optional: Some(false),
                ..Default::default()
            }),
            ..Default::default()
        }];
        let mounts = vec![corev1::VolumeMount {
            name: OIDC_EXTRA_CA_VOLUME.to_string(),
            mount_path: OIDC_EXTRA_CA_MOUNT_PATH.to_string(),
            read_only: Some(true),
            ..Default::default()
        }];

        (env, volumes, mounts)
    }

    pub fn new_statefulset(&self, pool: &Pool) -> Result<v1::StatefulSet, types::error::Error> {
        self.new_statefulset_with_tls_plan(pool, &TlsPlan::disabled())
    }

    pub fn new_statefulset_with_tls_plan(
        &self,
        pool: &Pool,
        tls_plan: &TlsPlan,
    ) -> Result<v1::StatefulSet, types::error::Error> {
        self.new_statefulset_with_tls_plan_and_cluster_domain(
            pool,
            tls_plan,
            cluster_dns::DEFAULT_CLUSTER_DOMAIN,
        )
    }

    pub(crate) fn new_statefulset_with_tls_plan_and_cluster_domain(
        &self,
        pool: &Pool,
        tls_plan: &TlsPlan,
        cluster_domain: &str,
    ) -> Result<v1::StatefulSet, types::error::Error> {
        self.validate_declared_workload_security_contexts()?;
        self.validate_additional_volumes()?;
        self.validate_readiness_probe()?;

        let labels = self.pool_labels(pool);
        let selector_labels = self.pool_selector_labels(pool);

        // Generate volume claim templates using helper function
        let volume_claim_templates = self.volume_claim_templates(pool)?;

        // Generate volume mounts for each volume
        // Default path is /data if not specified
        // Volume mount names must match the volume claim template names (vol-0, vol-1, etc.)
        // Mount paths follow RustFS convention: /data/rustfs0, /data/rustfs1, etc.
        let mut volume_mounts: Vec<corev1::VolumeMount> = (0..pool.persistence.volumes_per_server)
            .map(|i| corev1::VolumeMount {
                name: volume_claim_template_name(i),
                mount_path: data_volume_mount_path(pool.persistence.path.as_deref(), i),
                ..Default::default()
            })
            .collect();

        // Generate environment variables: operator-managed + user-provided
        let mut env_vars = Vec::new();

        // Add RUSTFS_VOLUMES environment variable for the inferred storage layout.
        let rustfs_volumes =
            self.rustfs_volumes_env_value(tls_plan.internode_scheme, cluster_domain)?;
        env_vars.push(corev1::EnvVar {
            name: "RUSTFS_VOLUMES".to_owned(),
            value: Some(rustfs_volumes),
            ..Default::default()
        });
        env_vars.extend(tls_plan.env.clone());
        let (oidc_env, mut oidc_volumes, mut oidc_mounts) = self.configure_oidc_extra_ca();
        env_vars.extend(oidc_env);

        // Add required RustFS environment variables
        env_vars.push(corev1::EnvVar {
            name: "RUSTFS_ADDRESS".to_owned(),
            value: Some(self.spec.network.as_ref().map_or_else(
                || rustfs_listen_address(None, 9000),
                |network| network.rustfs_listen_address(9000),
            )),
            ..Default::default()
        });

        env_vars.push(corev1::EnvVar {
            name: "RUSTFS_CONSOLE_ADDRESS".to_owned(),
            value: Some(self.spec.network.as_ref().map_or_else(
                || rustfs_listen_address(None, 9001),
                |network| network.rustfs_listen_address(9001),
            )),
            ..Default::default()
        });

        env_vars.push(corev1::EnvVar {
            name: "RUSTFS_CONSOLE_ENABLE".to_owned(),
            value: Some("true".to_owned()),
            ..Default::default()
        });

        // RustFS enables Admin V5 only with an explicit listener mode.
        // Keep management traffic off the Tenant's S3 listener.
        env_vars.push(corev1::EnvVar {
            name: ADMIN_LEGACY_ON_S3_ENV.to_owned(),
            value: Some("false".to_owned()),
            ..Default::default()
        });

        // Add credentials from Secret if credsSecret is specified
        if let Some(ref cfg) = self.spec.creds_secret
            && !cfg.name.is_empty()
        {
            env_vars.push(corev1::EnvVar {
                name: "RUSTFS_ACCESS_KEY".to_owned(),
                value_from: Some(corev1::EnvVarSource {
                    secret_key_ref: Some(corev1::SecretKeySelector {
                        name: cfg.name.clone(),
                        key: "accesskey".to_string(),
                        optional: Some(false),
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            });

            env_vars.push(corev1::EnvVar {
                name: "RUSTFS_SECRET_KEY".to_owned(),
                value_from: Some(corev1::EnvVarSource {
                    secret_key_ref: Some(corev1::SecretKeySelector {
                        name: cfg.name.clone(),
                        key: "secretkey".to_string(),
                        optional: Some(false),
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            });
        }

        // Keep internode RPC authentication independent from admin credentials when
        // the Tenant explicitly selects a dedicated Secret key. If omitted, RustFS
        // retains ownership of RPC secret resolution.
        if let Some(ref secret_ref) = self.spec.rpc_secret {
            env_vars.push(corev1::EnvVar {
                name: RPC_SECRET_ENV.to_owned(),
                value_from: Some(corev1::EnvVarSource {
                    secret_key_ref: Some(corev1::SecretKeySelector {
                        name: secret_ref.name.clone(),
                        key: secret_ref.key.clone(),
                        optional: Some(false),
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            });
        }

        // Merge with user-provided environment variables.
        // Preserve the legacy override behavior except for operator-managed runtime
        // values that must stay aligned with rendered mounts, probes, status, and hash.
        for user_env in &self.spec.env {
            if tls_plan.enabled && is_tls_operator_managed_env_var(&user_env.name) {
                continue;
            }
            if user_env.name == ADMIN_LEGACY_ON_S3_ENV
                || is_kms_operator_managed_env_var(&user_env.name)
            {
                continue;
            }
            if self.spec.rpc_secret.is_some() && user_env.name == RPC_SECRET_ENV {
                continue;
            }
            if self
                .spec
                .oidc
                .as_ref()
                .is_some_and(|oidc| oidc.extra_ca_cert_secret_ref.is_some())
                && user_env.name == OIDC_EXTRA_CA_ENV
            {
                continue;
            }
            // Remove any existing var with the same name to allow non-reserved overrides.
            env_vars.retain(|e| e.name != user_env.name);
            env_vars.push(user_env.clone());
        }

        // Configure logging based on tenant.spec.logging
        // Default: stdout (cloud-native best practice)
        let (mut pod_volumes, mut log_volume_mounts) = self.configure_logging()?;

        // Merge log volume mounts with data volume mounts
        volume_mounts.append(&mut log_volume_mounts);

        // Configure KMS / encryption environment variables and volumes
        let (kms_env, mut kms_volumes, mut kms_mounts) = self.configure_kms(pool);
        env_vars.extend(kms_env);
        pod_volumes.append(&mut kms_volumes);
        volume_mounts.append(&mut kms_mounts);
        pod_volumes.append(&mut oidc_volumes);
        volume_mounts.append(&mut oidc_mounts);
        pod_volumes.extend(tls_plan.volumes.clone());
        volume_mounts.extend(tls_plan.volume_mounts.clone());

        let mut additional_volumes = self.spec.additional_volumes.clone();
        additional_volumes.sort_by(|left, right| left.name.cmp(&right.name));
        pod_volumes.extend(additional_volumes);

        let mut additional_volume_mounts = self.spec.additional_volume_mounts.clone();
        additional_volume_mounts.sort_by(|left, right| {
            left.mount_path
                .cmp(&right.mount_path)
                .then_with(|| left.name.cmp(&right.name))
        });
        volume_mounts.extend(additional_volume_mounts);

        let security = effective_workload_security_context(
            self.spec.security_context.as_ref(),
            pool.security_context.as_ref(),
            self.spec.container_security_context.as_ref(),
            pool.container_security_context.as_ref(),
        );
        self.validate_effective_workload_identity(pool, &security)?;
        let host_users = effective_host_users(
            self.spec.host_users,
            security.pod_operator_defaults_delegated,
        );
        let EffectiveWorkloadSecurityContext {
            pod: pod_security_context,
            container: container_security_context,
            ..
        } = security;

        let mut readiness_probe = if tls_plan.mtls_enabled {
            let server_name = || {
                self.namespace().map(|namespace| {
                    cluster_dns::service_fqdn(
                        &self.headless_service_name(),
                        &namespace,
                        cluster_domain,
                    )
                })
            };
            match super::helper::mtls_readiness_probe_mode(&self.spec.env) {
                super::helper::MtlsReadinessProbeMode::Curl => {
                    let use_ipv6 = self
                        .spec
                        .network
                        .as_ref()
                        .is_some_and(|network| network.uses_ipv6());
                    mtls_readiness_probe(tls_plan, &server_name()?, use_ipv6)
                }
                super::helper::MtlsReadinessProbeMode::Rustfs => mtls_rustfs_readiness_probe(),
                super::helper::MtlsReadinessProbeMode::RustfsStrict => {
                    mtls_strict_rustfs_readiness_probe(&server_name()?)
                }
                super::helper::MtlsReadinessProbeMode::Tcp => tcp_probe(),
            }
        } else {
            http_probe("/health/ready", tls_plan.probe_scheme)
        };
        self.spec
            .readiness_probe
            .as_ref()
            .unwrap_or(&super::ReadinessProbeConfig::default())
            .apply_to(&mut readiness_probe);

        let container = corev1::Container {
            name: "rustfs".to_owned(),
            image: Some(super::helper::get_rustfs_image_or_default(
                self.spec.image.as_ref(),
            )),
            env: if env_vars.is_empty() {
                None
            } else {
                Some(env_vars)
            },
            ports: Some(vec![
                corev1::ContainerPort {
                    container_port: 9000,
                    name: Some("http".to_owned()),
                    protocol: Some("TCP".to_owned()),
                    ..Default::default()
                },
                corev1::ContainerPort {
                    container_port: 9001,
                    name: Some("console".to_owned()),
                    protocol: Some("TCP".to_owned()),
                    ..Default::default()
                },
            ]),
            volume_mounts: Some(volume_mounts),
            lifecycle: self.spec.lifecycle.clone(),
            // Apply pool-level resource requirements to container
            resources: pool.scheduling.resources.clone(),
            image_pull_policy: self
                .spec
                .image_pull_policy
                .as_ref()
                .map(ToString::to_string),
            liveness_probe: Some(if tls_plan.mtls_enabled {
                tcp_probe()
            } else {
                http_probe("/health", tls_plan.probe_scheme)
            }),
            readiness_probe: Some(readiness_probe),
            startup_probe: Some(if tls_plan.mtls_enabled {
                tcp_probe()
            } else {
                http_probe("/health", tls_plan.probe_scheme)
            }),
            termination_message_policy: Some("FallbackToLogsOnError".to_string()),
            security_context: Some(container_security_context),
            ..Default::default()
        };

        let mut pod_annotations = self.spec.pod_annotations.clone().unwrap_or_default();
        pod_annotations.remove(TLS_HASH_ANNOTATION);
        pod_annotations.extend(tls_plan.pod_template_annotations.clone());

        Ok(v1::StatefulSet {
            metadata: metav1::ObjectMeta {
                name: Some(stateful_name(self, pool)),
                namespace: self.namespace().ok(),
                owner_references: Some(vec![self.new_owner_ref()]),
                labels: Some(labels.clone()),
                ..Default::default()
            },
            spec: Some(v1::StatefulSetSpec {
                replicas: Some(pool.servers),
                service_name: Some(self.headless_service_name()),
                pod_management_policy: Some(
                    self.spec
                        .pod_management_policy
                        .as_ref()
                        .cloned()
                        .unwrap_or_default()
                        .to_string(),
                ),
                selector: metav1::LabelSelector {
                    match_labels: Some(selector_labels),
                    ..Default::default()
                },
                update_strategy: self.spec.service_account_name.is_none().then(|| {
                    v1::StatefulSetUpdateStrategy {
                        type_: Some("RollingUpdate".to_string()),
                        rolling_update: Some(v1::RollingUpdateStatefulSetStrategy {
                            partition: Some(0),
                            ..Default::default()
                        }),
                    }
                }),
                template: corev1::PodTemplateSpec {
                    metadata: Some(metav1::ObjectMeta {
                        labels: Some(labels),
                        annotations: (!pod_annotations.is_empty()).then_some(pod_annotations),
                        ..Default::default()
                    }),
                    spec: Some(corev1::PodSpec {
                        service_account_name: Some(self.service_account_name()),
                        automount_service_account_token: self
                            .spec
                            .service_account_name
                            .is_none()
                            .then_some(false),
                        host_users,
                        containers: vec![container],
                        security_context: Some(pod_security_context),
                        volumes: Some(pod_volumes),
                        scheduler_name: self.spec.scheduler.clone(),
                        // Pool-level priority class overrides tenant-level
                        priority_class_name: pool
                            .scheduling
                            .priority_class_name
                            .clone()
                            .or_else(|| self.spec.priority_class_name.clone()),
                        // Pool-level scheduling controls
                        node_selector: pool.scheduling.node_selector.clone(),
                        affinity: pool.scheduling.affinity.clone(),
                        tolerations: pool.scheduling.tolerations.clone(),
                        topology_spread_constraints: pool
                            .scheduling
                            .topology_spread_constraints
                            .clone(),
                        image_pull_secrets: self.spec.image_pull_secret.clone().map(|s| vec![s]),
                        ..Default::default()
                    }),
                },
                volume_claim_templates: Some(volume_claim_templates),
                ..Default::default()
            }),
            ..Default::default()
        })
    }

    /// Checks if a StatefulSet needs to be updated based on differences between
    /// the existing StatefulSet and the desired state defined in the Tenant spec.
    ///
    /// This method performs a semantic comparison of key StatefulSet fields to
    /// determine if an update is necessary, avoiding unnecessary API calls.
    ///
    /// # Returns
    /// - `Ok(true)` if the StatefulSet needs to be updated
    /// - `Ok(false)` if the StatefulSet matches the desired state
    /// - `Err` if comparison fails
    pub fn statefulset_needs_update(
        &self,
        existing: &v1::StatefulSet,
        pool: &Pool,
    ) -> Result<bool, types::error::Error> {
        self.statefulset_needs_update_with_tls_plan(existing, pool, &TlsPlan::disabled())
    }

    pub fn statefulset_needs_update_with_tls_plan(
        &self,
        existing: &v1::StatefulSet,
        pool: &Pool,
        tls_plan: &TlsPlan,
    ) -> Result<bool, types::error::Error> {
        self.statefulset_needs_update_with_tls_plan_and_cluster_domain(
            existing,
            pool,
            tls_plan,
            cluster_dns::DEFAULT_CLUSTER_DOMAIN,
        )
    }

    pub(crate) fn statefulset_needs_update_with_tls_plan_and_cluster_domain(
        &self,
        existing: &v1::StatefulSet,
        pool: &Pool,
        tls_plan: &TlsPlan,
        cluster_domain: &str,
    ) -> Result<bool, types::error::Error> {
        let desired =
            self.new_statefulset_with_tls_plan_and_cluster_domain(pool, tls_plan, cluster_domain)?;

        // Compare key spec fields that should trigger updates
        let existing_spec = existing
            .spec
            .as_ref()
            .ok_or(types::error::Error::InternalError {
                msg: "Existing StatefulSet missing spec".to_string(),
            })?;

        let desired_spec = desired
            .spec
            .as_ref()
            .ok_or(types::error::Error::InternalError {
                msg: "Desired StatefulSet missing spec".to_string(),
            })?;

        // Check replicas (server count)
        if existing_spec.replicas != desired_spec.replicas {
            return Ok(true);
        }

        // Check pod management policy
        if existing_spec.pod_management_policy != desired_spec.pod_management_policy {
            return Ok(true);
        }

        // Compare pod template spec
        let existing_template = &existing_spec.template;
        let desired_template = &desired_spec.template;

        // Check if pod template metadata labels changed
        if existing_template
            .metadata
            .as_ref()
            .and_then(|m| m.labels.as_ref())
            != desired_template
                .metadata
                .as_ref()
                .and_then(|m| m.labels.as_ref())
        {
            return Ok(true);
        }

        let live_annotations = existing_template
            .metadata
            .as_ref()
            .and_then(|m| m.annotations.as_ref());
        let desired_annotations = desired_template
            .metadata
            .as_ref()
            .and_then(|m| m.annotations.as_ref());
        let (owned, _) = pod_annotation_owners(existing);
        // Claim declared keys even when a manual patch already set the requested value.
        // Unrelated annotations can be managed independently on the same template.
        let annotations_changed = if existing.metadata.managed_fields.is_some() {
            desired_annotations
                .into_iter()
                .flatten()
                .any(|(key, value)| {
                    live_annotations.and_then(|live| live.get(key)) != Some(value)
                        || !owned.contains(key.as_str())
                })
                || owned.iter().any(|key| {
                    !desired_annotations.is_some_and(|desired| desired.contains_key(*key))
                })
        } else {
            live_annotations != desired_annotations
        };
        if annotations_changed {
            return Ok(true);
        }

        let existing_pod_spec =
            existing_template
                .spec
                .as_ref()
                .ok_or(types::error::Error::InternalError {
                    msg: "Existing pod template missing spec".to_string(),
                })?;

        let desired_pod_spec =
            desired_template
                .spec
                .as_ref()
                .ok_or(types::error::Error::InternalError {
                    msg: "Desired pod template missing spec".to_string(),
                })?;

        // Check service account
        if existing_pod_spec.service_account_name != desired_pod_spec.service_account_name {
            return Ok(true);
        }

        if existing_pod_spec.host_users != desired_pod_spec.host_users {
            return Ok(true);
        }

        // Operator-created ServiceAccounts do not require Kubernetes API access. Compare this
        // field only for the default ServiceAccount so custom workload identity webhooks remain
        // free to manage token projection without causing a reconcile loop.
        if self.spec.service_account_name.is_none()
            && existing_pod_spec.automount_service_account_token
                != desired_pod_spec.automount_service_account_token
        {
            return Ok(true);
        }

        if self.spec.service_account_name.is_none()
            && !uses_unpartitioned_rolling_update(existing_spec.update_strategy.as_ref())
        {
            return Ok(true);
        }

        // Check scheduler
        if existing_pod_spec.scheduler_name != desired_pod_spec.scheduler_name {
            return Ok(true);
        }

        // Check priority class
        if existing_pod_spec.priority_class_name != desired_pod_spec.priority_class_name {
            return Ok(true);
        }

        // Check image pull secrets
        if existing_pod_spec.image_pull_secrets != desired_pod_spec.image_pull_secrets {
            return Ok(true);
        }

        // Check pod volumes (TLS Secret/CA mounts live here).
        if serde_json::to_value(&existing_pod_spec.volumes)?
            != serde_json::to_value(&desired_pod_spec.volumes)?
        {
            return Ok(true);
        }

        // Check node selector
        if existing_pod_spec.node_selector != desired_pod_spec.node_selector {
            return Ok(true);
        }

        // Check affinity (compare as JSON to handle deep equality)
        if serde_json::to_value(&existing_pod_spec.affinity)?
            != serde_json::to_value(&desired_pod_spec.affinity)?
        {
            return Ok(true);
        }

        // Check tolerations
        if serde_json::to_value(&existing_pod_spec.tolerations)?
            != serde_json::to_value(&desired_pod_spec.tolerations)?
        {
            return Ok(true);
        }

        // Check topology spread constraints
        if serde_json::to_value(&existing_pod_spec.topology_spread_constraints)?
            != serde_json::to_value(&desired_pod_spec.topology_spread_constraints)?
        {
            return Ok(true);
        }

        // Check pod security context (runAsUser, runAsGroup, fsGroup, runAsNonRoot)
        if serde_json::to_value(&existing_pod_spec.security_context)?
            != serde_json::to_value(&desired_pod_spec.security_context)?
        {
            return Ok(true);
        }

        // Compare container specs
        if existing_pod_spec.containers.is_empty() || desired_pod_spec.containers.is_empty() {
            return Err(types::error::Error::InternalError {
                msg: "Pod spec missing container".to_string(),
            });
        }

        let existing_container = &existing_pod_spec.containers[0];
        let desired_container = &desired_pod_spec.containers[0];

        if !readiness_probes_equal(
            existing_container.readiness_probe.as_ref(),
            desired_container.readiness_probe.as_ref(),
        ) {
            return Ok(true);
        }

        // Check image
        if existing_container.image != desired_container.image {
            return Ok(true);
        }

        // Check image pull policy
        if existing_container.image_pull_policy != desired_container.image_pull_policy {
            return Ok(true);
        }

        // Check RustFS container security context.
        if serde_json::to_value(&existing_container.security_context)?
            != serde_json::to_value(&desired_container.security_context)?
        {
            return Ok(true);
        }

        // Check environment variables (compare as JSON for deep equality)
        if serde_json::to_value(&existing_container.env)?
            != serde_json::to_value(&desired_container.env)?
        {
            return Ok(true);
        }

        // Check resources (compare as JSON for deep equality)
        if serde_json::to_value(&existing_container.resources)?
            != serde_json::to_value(&desired_container.resources)?
        {
            return Ok(true);
        }

        // Check lifecycle hooks
        if serde_json::to_value(&existing_container.lifecycle)?
            != serde_json::to_value(&desired_container.lifecycle)?
        {
            return Ok(true);
        }

        // Check volume mounts (compare as JSON for deep equality)
        if serde_json::to_value(&existing_container.volume_mounts)?
            != serde_json::to_value(&desired_container.volume_mounts)?
        {
            return Ok(true);
        }

        // Check container probes (mTLS switches HTTP probes to TCP/exec probes)
        if normalize_probe_for_comparison(existing_container.liveness_probe.as_ref())
            != normalize_probe_for_comparison(desired_container.liveness_probe.as_ref())
            || normalize_probe_for_comparison(existing_container.startup_probe.as_ref())
                != normalize_probe_for_comparison(desired_container.startup_probe.as_ref())
        {
            return Ok(true);
        }

        // If we reach here, no updates are needed
        Ok(false)
    }

    fn uses_implicit_local_kms_key_directory(&self) -> bool {
        self.spec.encryption.as_ref().is_some_and(|enc| {
            enc.enabled
                && enc.backend == KmsBackendType::Local
                && enc
                    .local
                    .as_ref()
                    .and_then(|local| local.key_directory.as_deref())
                    .is_none()
        })
    }

    fn blocked_local_kms_implicit_default_migration(
        &self,
        existing_spec: &v1::StatefulSetSpec,
        desired_spec: &v1::StatefulSetSpec,
    ) -> Option<(String, String)> {
        if !self.uses_implicit_local_kms_key_directory() {
            return None;
        }

        let existing_container = first_container(existing_spec)?;
        let existing_key_dirs = local_kms_key_dir_env_values(existing_container);
        if !existing_key_dirs.contains(&LEGACY_LOCAL_KMS_KEY_DIR) {
            return None;
        }

        let desired_container = first_container(desired_spec)?;
        let desired_key_dirs = local_kms_key_dir_env_values(desired_container);
        let desired_key_dir = desired_key_dirs
            .iter()
            .copied()
            .find(|dir| *dir != LEGACY_LOCAL_KMS_KEY_DIR)
            .or_else(|| desired_key_dirs.first().copied())?;
        (desired_key_dir != LEGACY_LOCAL_KMS_KEY_DIR).then(|| {
            (
                LEGACY_LOCAL_KMS_KEY_DIR.to_string(),
                desired_key_dir.to_string(),
            )
        })
    }

    /// Validates that a StatefulSet update is safe by checking for changes to
    /// immutable fields that would cause API rejection.
    ///
    /// StatefulSet has several immutable fields that cannot be changed after creation:
    /// - spec.selector: Pod selector labels cannot be modified
    /// - spec.volumeClaimTemplates: PVC templates cannot be modified
    /// - spec.serviceName: Headless service name cannot be changed
    ///
    /// # Returns
    /// - `Ok(())` if the update is safe
    /// - `Err` if the update would modify immutable fields
    pub fn validate_statefulset_update(
        &self,
        existing: &v1::StatefulSet,
        pool: &Pool,
    ) -> Result<(), types::error::Error> {
        self.validate_statefulset_update_with_tls_plan(existing, pool, &TlsPlan::disabled())
    }

    pub fn validate_statefulset_update_with_tls_plan(
        &self,
        existing: &v1::StatefulSet,
        pool: &Pool,
        tls_plan: &TlsPlan,
    ) -> Result<(), types::error::Error> {
        self.validate_statefulset_update_with_tls_plan_and_cluster_domain(
            existing,
            pool,
            tls_plan,
            cluster_dns::DEFAULT_CLUSTER_DOMAIN,
        )
    }

    pub(crate) fn validate_statefulset_update_with_tls_plan_and_cluster_domain(
        &self,
        existing: &v1::StatefulSet,
        pool: &Pool,
        tls_plan: &TlsPlan,
        cluster_domain: &str,
    ) -> Result<(), types::error::Error> {
        let desired =
            self.new_statefulset_with_tls_plan_and_cluster_domain(pool, tls_plan, cluster_domain)?;

        let existing_spec = existing
            .spec
            .as_ref()
            .ok_or(types::error::Error::InternalError {
                msg: "Existing StatefulSet missing spec".to_string(),
            })?;

        let desired_spec = desired
            .spec
            .as_ref()
            .ok_or(types::error::Error::InternalError {
                msg: "Desired StatefulSet missing spec".to_string(),
            })?;

        let ss_name = existing
            .metadata
            .name
            .as_ref()
            .unwrap_or(&"<unknown>".to_string())
            .clone();

        if let Some((existing_key_dir, desired_key_dir)) =
            self.blocked_local_kms_implicit_default_migration(existing_spec, desired_spec)
        {
            return Err(types::error::Error::KmsMigrationBlocked {
                name: self.name(),
                message: format!(
                    "Local KMS default key directory migration for StatefulSet '{}' is blocked: existing pods use legacy non-PVC path '{}', while the desired implicit default is '{}'. Copy existing key files and .master-key.salt into '{}', then set spec.encryption.local.keyDirectory explicitly to that PVC-backed path before rolling the StatefulSet.",
                    ss_name, existing_key_dir, desired_key_dir, desired_key_dir
                ),
            });
        }

        // MinIO-compatible expansion model: an existing pool's server count is
        // immutable. Horizontal capacity expansion must add a new pool.
        if existing_spec.replicas != desired_spec.replicas {
            return Err(types::error::Error::ImmutableFieldModified {
                name: ss_name,
                field: "spec.replicas".to_string(),
                message: "Cannot change pool servers for an existing StatefulSet. Add a new pool to expand capacity.".to_string(),
            });
        }

        // Validate selector is unchanged (immutable field)
        if serde_json::to_value(&existing_spec.selector)?
            != serde_json::to_value(&desired_spec.selector)?
        {
            return Err(types::error::Error::ImmutableFieldModified {
                name: ss_name,
                field: "spec.selector".to_string(),
                message: "StatefulSet selector cannot be modified. Pool name may have changed."
                    .to_string(),
            });
        }

        // Validate serviceName is unchanged (immutable field)
        if existing_spec.service_name != desired_spec.service_name {
            return Err(types::error::Error::ImmutableFieldModified {
                name: ss_name,
                field: "spec.serviceName".to_string(),
                message: "StatefulSet serviceName cannot be modified.".to_string(),
            });
        }

        // Validate volumeClaimTemplates are unchanged (immutable field).
        let existing_vcts = existing_spec.volume_claim_templates.as_ref();
        let desired_vcts = desired_spec.volume_claim_templates.as_ref();

        // Check if the number of volume claim templates changed
        let existing_vct_count = existing_vcts.map(|v| v.len()).unwrap_or(0);
        let desired_vct_count = desired_vcts.map(|v| v.len()).unwrap_or(0);

        if existing_vct_count != desired_vct_count {
            return Err(types::error::Error::ImmutableFieldModified {
                name: ss_name,
                field: "spec.volumeClaimTemplates".to_string(),
                message: format!(
                    "Cannot change volumesPerServer from {} to {}. This would modify volumeClaimTemplates which is immutable.",
                    existing_vct_count, desired_vct_count
                ),
            });
        }

        // Check if volume claim template names changed (indicates structure change)
        if let (Some(existing_vcts), Some(desired_vcts)) = (existing_vcts, desired_vcts) {
            for (i, (existing_vct, desired_vct)) in
                existing_vcts.iter().zip(desired_vcts.iter()).enumerate()
            {
                let existing_name = existing_vct.metadata.name.as_deref().unwrap_or("");
                let desired_name = desired_vct.metadata.name.as_deref().unwrap_or("");

                if existing_name != desired_name {
                    return Err(types::error::Error::ImmutableFieldModified {
                        name: ss_name,
                        field: format!("spec.volumeClaimTemplates[{}].metadata.name", i),
                        message: format!(
                            "Volume claim template name changed from '{}' to '{}'. This is not allowed.",
                            existing_name, desired_name
                        ),
                    });
                }

                let existing_vct_spec = existing_vct.spec.as_ref();
                let desired_vct_spec = desired_vct.spec.as_ref();
                let existing_storage = existing_vct_spec
                    .and_then(|spec| spec.resources.as_ref())
                    .and_then(|resources| resources.requests.as_ref())
                    .and_then(|requests| requests.get("storage"));
                let desired_storage = desired_vct_spec
                    .and_then(|spec| spec.resources.as_ref())
                    .and_then(|resources| resources.requests.as_ref())
                    .and_then(|requests| requests.get("storage"));

                if !quantities_semantically_equal(existing_storage, desired_storage) {
                    return Err(types::error::Error::ImmutableFieldModified {
                        name: ss_name.clone(),
                        field: format!(
                            "spec.volumeClaimTemplates[{}].spec.resources.requests.storage",
                            i
                        ),
                        message: format!(
                            "Storage request changed from '{}' to '{}'. Restore the original value; add a new pool to expand capacity.",
                            existing_storage
                                .map(|quantity| quantity.0.as_str())
                                .unwrap_or("<unset>"),
                            desired_storage
                                .map(|quantity| quantity.0.as_str())
                                .unwrap_or("<unset>")
                        ),
                    });
                }

                let existing_access_modes =
                    existing_vct_spec.and_then(|spec| spec.access_modes.as_ref());
                let desired_access_modes =
                    desired_vct_spec.and_then(|spec| spec.access_modes.as_ref());

                if existing_access_modes != desired_access_modes {
                    return Err(types::error::Error::ImmutableFieldModified {
                        name: ss_name.clone(),
                        field: format!("spec.volumeClaimTemplates[{}].spec.accessModes", i),
                        message: format!(
                            "Access modes changed from '{}' to '{}'. Restore the original value or add a new pool with the required access modes.",
                            existing_access_modes
                                .map(|modes| modes.join(", "))
                                .unwrap_or_else(|| "<unset>".to_string()),
                            desired_access_modes
                                .map(|modes| modes.join(", "))
                                .unwrap_or_else(|| "<unset>".to_string())
                        ),
                    });
                }

                // Check if storage class changed (also problematic)
                let existing_sc = existing_vct_spec.and_then(|s| s.storage_class_name.as_ref());
                let desired_sc = desired_vct_spec.and_then(|s| s.storage_class_name.as_ref());

                if existing_sc != desired_sc {
                    return Err(types::error::Error::ImmutableFieldModified {
                        name: ss_name.clone(),
                        field: format!("spec.volumeClaimTemplates[{}].spec.storageClassName", i),
                        message: format!(
                            "Storage class changed from '{:?}' to '{:?}'. This is not allowed.",
                            existing_sc, desired_sc
                        ),
                    });
                }
            }
        }

        Ok(())
    }
}

fn normalize_probe_for_comparison(probe: Option<&corev1::Probe>) -> Option<corev1::Probe> {
    let mut normalized = probe?.clone();
    normalized.timeout_seconds = Some(normalized.timeout_seconds.unwrap_or(1));
    normalized.period_seconds = Some(normalized.period_seconds.unwrap_or(10));
    normalized.success_threshold = Some(normalized.success_threshold.unwrap_or(1));
    normalized.failure_threshold = Some(normalized.failure_threshold.unwrap_or(3));
    if normalized.initial_delay_seconds == Some(0) {
        normalized.initial_delay_seconds = None;
    }
    if let Some(http_get) = normalized.http_get.as_mut()
        && http_get.scheme.is_none()
    {
        http_get.scheme = Some("HTTP".to_string());
    }
    Some(normalized)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::{
        DEFAULT_FS_GROUP, DEFAULT_RUN_AS_GROUP, DEFAULT_RUN_AS_USER,
        MAX_APP_ARMOR_LOCALHOST_PROFILE_LENGTH, RUNTIME_DEFAULT_IMAGE_ACK_ANNOTATION,
        quantities_semantically_equal, readiness_probes_equal, uses_unpartitioned_rolling_update,
        validate_declared_app_armor_profile, validate_declared_seccomp_profile,
    };
    use crate::types::v1alpha1::encryption::{
        EncryptionConfig, KmsBackendType, LocalKmsConfig, LocalKmsMasterKeySecretRef,
    };
    use crate::types::v1alpha1::logging::{LoggingConfig, LoggingMode};
    use crate::types::v1alpha1::security_context::{MAX_KUBERNETES_ID, PodSecurityContextOverride};
    use crate::types::v1alpha1::tenant::{
        OidcConfig, OidcExtraCaCertSecretRef, ReadinessProbeConfig, RpcSecretRef, Tenant,
    };
    use crate::types::v1alpha1::tls::{
        SecretKeyReference, TLS_HASH_ANNOTATION, TlsPlan, http_probe,
    };
    use k8s_openapi::api::apps::v1;
    use k8s_openapi::api::core::v1 as corev1;
    use k8s_openapi::apimachinery::pkg::api::resource::Quantity;

    fn image_pull_secret(name: &str) -> corev1::LocalObjectReference {
        corev1::LocalObjectReference {
            name: name.to_string(),
        }
    }

    fn volume_claim_template_spec(
        storage: &str,
        access_modes: &[&str],
    ) -> corev1::PersistentVolumeClaimSpec {
        let requests = std::collections::BTreeMap::from([(
            "storage".to_string(),
            k8s_openapi::apimachinery::pkg::api::resource::Quantity(storage.to_string()),
        )]);
        corev1::PersistentVolumeClaimSpec {
            access_modes: Some(
                access_modes
                    .iter()
                    .map(|mode| (*mode).to_string())
                    .collect(),
            ),
            resources: Some(corev1::VolumeResourceRequirements {
                requests: Some(requests),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn tls_plan(hash: &str) -> TlsPlan {
        TlsPlan::for_test("server-tls", hash)
    }

    fn runtime_default_seccomp_profile() -> corev1::SeccompProfile {
        corev1::SeccompProfile {
            type_: "RuntimeDefault".to_string(),
            ..Default::default()
        }
    }

    fn acknowledge_runtime_default_image(tenant: &mut Tenant, image: &str) {
        tenant.metadata.annotations.get_or_insert_default().insert(
            RUNTIME_DEFAULT_IMAGE_ACK_ANNOTATION.to_string(),
            image.to_string(),
        );
    }

    fn invalid_security_profile_error_message(tenant: &Tenant) -> String {
        match tenant.validate_workload_security_compatibility() {
            Err(crate::types::error::Error::InvalidWorkloadSecurityProfile { message, .. }) => {
                message
            }
            Ok(()) => panic!("workload security validation should fail"),
            Err(error) => panic!("unexpected workload security error: {error}"),
        }
    }

    type SetDeclaredId = fn(&mut Tenant, i64);

    fn declared_security_context_id_fields() -> Vec<(&'static str, SetDeclaredId)> {
        vec![
            ("spec.securityContext.runAsUser", |tenant, value| {
                tenant
                    .spec
                    .security_context
                    .get_or_insert_default()
                    .run_as_user = Some(value);
            }),
            ("spec.securityContext.runAsGroup", |tenant, value| {
                tenant
                    .spec
                    .security_context
                    .get_or_insert_default()
                    .run_as_group = Some(value);
            }),
            ("spec.securityContext.fsGroup", |tenant, value| {
                tenant
                    .spec
                    .security_context
                    .get_or_insert_default()
                    .fs_group = Some(value);
            }),
            (
                "spec.containerSecurityContext.runAsUser",
                |tenant, value| {
                    tenant
                        .spec
                        .container_security_context
                        .get_or_insert_default()
                        .run_as_user = Some(value);
                },
            ),
            (
                "spec.containerSecurityContext.runAsGroup",
                |tenant, value| {
                    tenant
                        .spec
                        .container_security_context
                        .get_or_insert_default()
                        .run_as_group = Some(value);
                },
            ),
            (
                "spec.pools[name=pool-0].securityContext.runAsUser",
                |tenant, value| {
                    tenant.spec.pools[0]
                        .security_context
                        .get_or_insert_default()
                        .run_as_user = Some(value);
                },
            ),
            (
                "spec.pools[name=pool-0].securityContext.runAsGroup",
                |tenant, value| {
                    tenant.spec.pools[0]
                        .security_context
                        .get_or_insert_default()
                        .run_as_group = Some(value);
                },
            ),
            (
                "spec.pools[name=pool-0].securityContext.fsGroup",
                |tenant, value| {
                    tenant.spec.pools[0]
                        .security_context
                        .get_or_insert_default()
                        .fs_group = Some(value);
                },
            ),
            (
                "spec.pools[name=pool-0].containerSecurityContext.runAsUser",
                |tenant, value| {
                    tenant.spec.pools[0]
                        .container_security_context
                        .get_or_insert_default()
                        .run_as_user = Some(value);
                },
            ),
            (
                "spec.pools[name=pool-0].containerSecurityContext.runAsGroup",
                |tenant, value| {
                    tenant.spec.pools[0]
                        .container_security_context
                        .get_or_insert_default()
                        .run_as_group = Some(value);
                },
            ),
        ]
    }

    #[test]
    fn declared_security_context_ids_reject_out_of_range_values_at_every_scope() {
        for (field_path, set_value) in declared_security_context_id_fields() {
            for value in [-1, MAX_KUBERNETES_ID + 1] {
                let mut tenant = crate::tests::create_test_tenant(None, None);
                set_value(&mut tenant, value);

                let message = invalid_security_profile_error_message(&tenant);
                assert!(
                    message.contains(field_path),
                    "missing field path for value {value}: {message}"
                );
                assert!(
                    message.contains("between 0 and 2147483647, inclusive"),
                    "missing valid range for value {value}: {message}"
                );

                let render_error = tenant
                    .new_statefulset(&tenant.spec.pools[0])
                    .expect_err("an out-of-range workload ID must fail before rendering");
                assert!(matches!(
                    render_error,
                    crate::types::error::Error::InvalidWorkloadSecurityProfile { message, .. }
                        if message.contains(field_path)
                ));
            }
        }
    }

    #[test]
    fn declared_security_context_ids_accept_kubernetes_boundaries_at_every_scope() {
        for (field_path, set_value) in declared_security_context_id_fields() {
            for value in [0, MAX_KUBERNETES_ID] {
                let mut tenant = crate::tests::create_test_tenant(None, None);
                set_value(&mut tenant, value);

                tenant
                    .validate_workload_security_compatibility()
                    .unwrap_or_else(|error| {
                        panic!("{field_path} should accept boundary value {value}: {error}")
                    });
                tenant
                    .new_statefulset(&tenant.spec.pools[0])
                    .unwrap_or_else(|error| {
                        panic!("{field_path} should render boundary value {value}: {error}")
                    });
            }
        }
    }

    #[test]
    fn seccomp_localhost_profile_uses_kubernetes_descending_path_rules() {
        validate_declared_seccomp_profile(
            "spec.securityContext.seccompProfile",
            "Localhost",
            Some("profiles/rustfs.json"),
        )
        .expect("relative descending path should be valid");

        for (profile, detail) in [
            ("", "must be nonblank"),
            ("/profiles/rustfs.json", "must be a relative path"),
            ("profiles/../rustfs.json", "must not contain '..'"),
            ("../profiles/rustfs.json", "must not contain '..'"),
        ] {
            let error = validate_declared_seccomp_profile(
                "spec.securityContext.seccompProfile",
                "Localhost",
                Some(profile),
            )
            .expect_err("invalid seccomp Localhost path should be rejected");
            assert!(
                error.contains(detail),
                "unexpected validation error: {error}"
            );
        }
    }

    #[test]
    fn app_armor_localhost_profile_uses_kubernetes_name_rules() {
        validate_declared_app_armor_profile(
            "spec.containerSecurityContext.appArmorProfile",
            "Localhost",
            Some("profiles/rustfs"),
        )
        .expect("unpadded AppArmor profile name should be valid");

        let maximum_length = "a".repeat(MAX_APP_ARMOR_LOCALHOST_PROFILE_LENGTH);
        validate_declared_app_armor_profile(
            "spec.containerSecurityContext.appArmorProfile",
            "Localhost",
            Some(&maximum_length),
        )
        .expect("a 4095-byte AppArmor Localhost name should be valid");

        for (profile, detail) in [
            ("", "must be nonblank"),
            (" profiles/rustfs", "must not be padded with whitespace"),
            ("profiles/rustfs ", "must not be padded with whitespace"),
        ] {
            let error = validate_declared_app_armor_profile(
                "spec.containerSecurityContext.appArmorProfile",
                "Localhost",
                Some(profile),
            )
            .expect_err("invalid AppArmor Localhost name should be rejected");
            assert!(
                error.contains(detail),
                "unexpected validation error: {error}"
            );
        }

        let oversized = "a".repeat(MAX_APP_ARMOR_LOCALHOST_PROFILE_LENGTH + 1);
        let error = validate_declared_app_armor_profile(
            "spec.containerSecurityContext.appArmorProfile",
            "Localhost",
            Some(&oversized),
        )
        .expect_err("oversized AppArmor Localhost name should be rejected");
        assert!(
            error.contains("must be at most 4095 bytes"),
            "unexpected validation error: {error}"
        );
    }

    fn env_value<'a>(container: &'a corev1::Container, name: &str) -> Option<&'a str> {
        container
            .env
            .as_ref()?
            .iter()
            .find(|var| var.name == name)?
            .value
            .as_deref()
    }

    fn set_env_value(container: &mut corev1::Container, name: &str, value: &str) {
        let env = container
            .env
            .as_mut()
            .expect("container should have environment variables");
        if let Some(var) = env.iter_mut().find(|var| var.name == name) {
            var.value = Some(value.to_string());
        } else {
            env.push(corev1::EnvVar {
                name: name.to_string(),
                value: Some(value.to_string()),
                ..Default::default()
            });
        }
    }

    fn local_master_key_selector() -> LocalKmsMasterKeySecretRef {
        LocalKmsMasterKeySecretRef {
            name: "local-kms-master-key".to_string(),
            key: "local-master-key".to_string(),
        }
    }

    #[test]
    fn tenant_management_listener_enables_v5_and_updates_existing_templates() {
        let tenant = crate::tests::create_test_tenant(None, None);
        let pool = &tenant.spec.pools[0];
        let mut current = tenant.new_statefulset(pool).unwrap();
        assert!(!tenant.statefulset_needs_update(&current, pool).unwrap());
        let spec = current.spec.as_mut().unwrap();
        let container = &mut spec.template.spec.as_mut().unwrap().containers[0];
        assert_eq!(
            env_value(container, "RUSTFS_ADMIN_LEGACY_ON_S3"),
            Some("false")
        );
        assert_eq!(env_value(container, "RUSTFS_CONSOLE_ENABLE"), Some("true"));
        for key in [
            "RUSTFS_CONSOLE_S3_ENDPOINT",
            "RUSTFS_CONSOLE_STS_ENDPOINT",
            "RUSTFS_CORS_ALLOWED_ORIGINS",
        ] {
            assert_eq!(env_value(container, key), None);
        }
        container
            .env
            .as_mut()
            .unwrap()
            .retain(|v| v.name != "RUSTFS_ADMIN_LEGACY_ON_S3");
        assert!(tenant.statefulset_needs_update(&current, pool).unwrap());
    }

    #[test]
    fn tenant_management_listener_rejects_legacy_routes_and_preserves_browser_endpoints() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        let browser = [
            ("RUSTFS_CONSOLE_S3_ENDPOINT", "https://objects.example.org"),
            (
                "RUSTFS_CONSOLE_STS_ENDPOINT",
                "https://identity.example.org",
            ),
            ("RUSTFS_CORS_ALLOWED_ORIGINS", "https://console.example.org"),
        ];
        for (name, value) in browser
            .into_iter()
            .chain([("RUSTFS_ADMIN_LEGACY_ON_S3", "true")])
        {
            tenant.spec.env.push(corev1::EnvVar {
                name: name.to_owned(),
                value: Some(value.to_owned()),
                ..Default::default()
            });
        }
        let pool = &tenant.spec.pools[0];
        for plan in [TlsPlan::disabled(), tls_plan("sha256:current")] {
            let current = tenant.new_statefulset_with_tls_plan(pool, &plan).unwrap();
            let container = super::first_container(current.spec.as_ref().unwrap()).unwrap();
            let mut settings = container
                .env
                .as_ref()
                .unwrap()
                .iter()
                .filter(|v| v.name == "RUSTFS_ADMIN_LEGACY_ON_S3");
            let setting = settings.next().unwrap();
            assert_eq!(setting.value.as_deref(), Some("false"));
            assert!(setting.value_from.is_none());
            assert!(settings.next().is_none());
            for (key, value) in browser {
                assert_eq!(env_value(container, key), Some(value));
            }
            assert!(
                !tenant
                    .statefulset_needs_update_with_tls_plan(&current, pool, &plan)
                    .unwrap()
            );
        }
    }

    #[test]
    fn disabled_tls_statefulset_keeps_http_and_has_no_tls_wiring() {
        let tenant = crate::tests::create_test_tenant(None, None);
        let pool = &tenant.spec.pools[0];

        let statefulset = tenant
            .new_statefulset(pool)
            .expect("Should create StatefulSet without TLS");

        let template = statefulset.spec.unwrap().template;
        assert!(
            template
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.annotations.as_ref())
                .is_none_or(|annotations| !annotations.contains_key("operator.rustfs.com/tls-hash"))
        );

        let pod_spec = template.spec.unwrap();
        assert!(pod_spec.volumes.as_ref().is_none_or(|volumes| {
            !volumes
                .iter()
                .any(|volume| volume.name.starts_with("rustfs-tls"))
        }));

        let container = &pod_spec.containers[0];
        assert!(
            env_value(container, "RUSTFS_VOLUMES")
                .is_some_and(|value| value.starts_with("http://"))
        );
        assert!(env_value(container, "RUSTFS_TLS_PATH").is_none());
        assert_eq!(
            container
                .liveness_probe
                .as_ref()
                .and_then(|probe| probe.http_get.as_ref())
                .and_then(|http_get| http_get.scheme.as_deref()),
            Some("HTTP")
        );
        assert_eq!(
            container
                .readiness_probe
                .as_ref()
                .and_then(|probe| probe.http_get.as_ref())
                .and_then(|http_get| http_get.path.as_deref()),
            Some("/health/ready")
        );
        assert_eq!(
            container
                .startup_probe
                .as_ref()
                .and_then(|probe| probe.http_get.as_ref())
                .and_then(|http_get| http_get.scheme.as_deref()),
            Some("HTTP")
        );
        assert_eq!(
            container.termination_message_policy.as_deref(),
            Some("FallbackToLogsOnError")
        );
        assert!(container.volume_mounts.as_ref().is_none_or(|mounts| {
            !mounts
                .iter()
                .any(|mount| mount.name.starts_with("rustfs-tls"))
        }));
    }

    #[test]
    fn omitted_rpc_secret_leaves_rpc_auth_resolution_to_rustfs() {
        let tenant = crate::tests::create_test_tenant(None, None);
        let pool = &tenant.spec.pools[0];

        let statefulset = tenant
            .new_statefulset(pool)
            .expect("Should create StatefulSet without an RPC Secret");
        let container = &statefulset.spec.unwrap().template.spec.unwrap().containers[0];

        assert!(
            container
                .env
                .as_ref()
                .is_none_or(|env| env.iter().all(|var| var.name != "RUSTFS_RPC_SECRET"))
        );
    }

    #[test]
    fn rpc_secret_maps_selected_secret_key_and_owns_the_env_var() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.rpc_secret = Some(RpcSecretRef {
            name: "tenant-rpc-auth".to_string(),
            key: "rpc-secret".to_string(),
        });
        tenant.spec.env.push(corev1::EnvVar {
            name: "RUSTFS_RPC_SECRET".to_string(),
            value: Some("raw-override-must-not-win".to_string()),
            ..Default::default()
        });
        let pool = &tenant.spec.pools[0];

        let statefulset = tenant
            .new_statefulset(pool)
            .expect("Should create StatefulSet with an RPC Secret");
        let container = &statefulset.spec.unwrap().template.spec.unwrap().containers[0];
        let rpc_env = container
            .env
            .as_ref()
            .unwrap()
            .iter()
            .filter(|var| var.name == "RUSTFS_RPC_SECRET")
            .collect::<Vec<_>>();

        assert_eq!(rpc_env.len(), 1);
        assert_eq!(rpc_env[0].value, None);
        assert_eq!(
            rpc_env[0]
                .value_from
                .as_ref()
                .and_then(|source| source.secret_key_ref.as_ref()),
            Some(&corev1::SecretKeySelector {
                name: "tenant-rpc-auth".to_string(),
                key: "rpc-secret".to_string(),
                optional: Some(false),
            })
        );
    }

    #[test]
    fn raw_rpc_secret_env_remains_supported_without_rpc_secret_ref() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.env.push(corev1::EnvVar {
            name: "RUSTFS_RPC_SECRET".to_string(),
            value: Some("legacy-explicit-rpc-secret".to_string()),
            ..Default::default()
        });
        let pool = &tenant.spec.pools[0];

        let statefulset = tenant
            .new_statefulset(pool)
            .expect("Should preserve the legacy raw RPC Secret environment variable");
        let container = &statefulset.spec.unwrap().template.spec.unwrap().containers[0];

        assert_eq!(
            env_value(container, "RUSTFS_RPC_SECRET"),
            Some("legacy-explicit-rpc-secret")
        );
    }

    #[test]
    fn oidc_extra_ca_mounts_selected_secret_key_without_sub_path() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.oidc = Some(OidcConfig {
            extra_ca_cert_secret_ref: Some(OidcExtraCaCertSecretRef {
                name: "authentik-ca".to_string(),
                key: "bundle.pem".to_string(),
            }),
        });
        tenant.spec.env.push(corev1::EnvVar {
            name: "RUSTFS_EXTRA_CA_CERT".to_string(),
            value: Some("/wrong/override.pem".to_string()),
            ..Default::default()
        });
        let pool = &tenant.spec.pools[0];

        let statefulset = tenant
            .new_statefulset(pool)
            .expect("Should create StatefulSet with OIDC extra CA trust");
        let pod_spec = statefulset.spec.unwrap().template.spec.unwrap();
        let container = &pod_spec.containers[0];

        assert_eq!(
            env_value(container, "RUSTFS_EXTRA_CA_CERT"),
            Some("/var/run/rustfs/oidc-extra-ca/ca.pem")
        );
        assert_eq!(
            container
                .env
                .as_ref()
                .unwrap()
                .iter()
                .filter(|var| var.name == "RUSTFS_EXTRA_CA_CERT")
                .count(),
            1
        );

        let mount = container
            .volume_mounts
            .as_ref()
            .unwrap()
            .iter()
            .find(|mount| mount.name == "rustfs-oidc-extra-ca")
            .expect("OIDC extra CA volume mount should exist");
        assert_eq!(mount.mount_path, "/var/run/rustfs/oidc-extra-ca");
        assert_eq!(mount.read_only, Some(true));
        assert_eq!(
            mount.sub_path, None,
            "Secret rotation requires a directory mount"
        );

        let secret = pod_spec
            .volumes
            .as_ref()
            .unwrap()
            .iter()
            .find(|volume| volume.name == "rustfs-oidc-extra-ca")
            .and_then(|volume| volume.secret.as_ref())
            .expect("OIDC extra CA Secret volume should exist");
        assert_eq!(secret.secret_name.as_deref(), Some("authentik-ca"));
        assert_eq!(secret.optional, Some(false));
        assert_eq!(
            secret.items.as_deref(),
            Some(
                [corev1::KeyToPath {
                    key: "bundle.pem".to_string(),
                    path: "ca.pem".to_string(),
                    ..Default::default()
                }]
                .as_slice()
            )
        );
    }

    #[test]
    fn raw_oidc_extra_ca_env_remains_supported_without_managed_secret_ref() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.env.push(corev1::EnvVar {
            name: "RUSTFS_EXTRA_CA_CERT".to_string(),
            value: Some("/custom/ca.pem".to_string()),
            ..Default::default()
        });
        let pool = &tenant.spec.pools[0];

        let statefulset = tenant
            .new_statefulset(pool)
            .expect("Should preserve an unmanaged OIDC extra CA environment variable");
        let pod_spec = statefulset.spec.unwrap().template.spec.unwrap();
        let container = &pod_spec.containers[0];

        assert_eq!(
            env_value(container, "RUSTFS_EXTRA_CA_CERT"),
            Some("/custom/ca.pem")
        );
        assert!(pod_spec.volumes.as_ref().is_none_or(|volumes| {
            volumes
                .iter()
                .all(|volume| volume.name != "rustfs-oidc-extra-ca")
        }));
    }

    #[test]
    fn additional_secret_volume_supports_rustfs_extra_ca_cert() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.env.push(corev1::EnvVar {
            name: "RUSTFS_EXTRA_CA_CERT".to_string(),
            value: Some("/etc/rustfs/custom-ca/ca.crt".to_string()),
            ..Default::default()
        });
        tenant.spec.additional_volumes.push(corev1::Volume {
            name: "custom-ca".to_string(),
            secret: Some(corev1::SecretVolumeSource {
                secret_name: Some("custom-ca".to_string()),
                optional: Some(false),
                ..Default::default()
            }),
            ..Default::default()
        });
        tenant
            .spec
            .additional_volume_mounts
            .push(corev1::VolumeMount {
                name: "custom-ca".to_string(),
                mount_path: "/etc/rustfs/custom-ca".to_string(),
                read_only: Some(true),
                ..Default::default()
            });

        let statefulset = tenant
            .new_statefulset(&tenant.spec.pools[0])
            .expect("additional CA volume should render");
        let pod_spec = statefulset.spec.unwrap().template.spec.unwrap();
        let container = &pod_spec.containers[0];

        assert_eq!(
            env_value(container, "RUSTFS_EXTRA_CA_CERT"),
            Some("/etc/rustfs/custom-ca/ca.crt")
        );
        assert_eq!(
            pod_spec
                .volumes
                .as_ref()
                .unwrap()
                .iter()
                .find(|volume| volume.name == "custom-ca")
                .and_then(|volume| volume.secret.as_ref())
                .and_then(|secret| secret.secret_name.as_deref()),
            Some("custom-ca")
        );
        assert_eq!(
            container
                .volume_mounts
                .as_ref()
                .unwrap()
                .iter()
                .find(|mount| mount.name == "custom-ca")
                .map(|mount| (mount.mount_path.as_str(), mount.read_only, &mount.sub_path)),
            Some(("/etc/rustfs/custom-ca", Some(true), &None))
        );
    }

    #[test]
    fn omitted_additional_volumes_do_not_change_tenant_json() {
        let tenant = crate::tests::create_test_tenant(None, None);
        let spec = serde_json::to_value(&tenant.spec).expect("Tenant spec should serialize");

        assert!(spec.get("additionalVolumes").is_none());
        assert!(spec.get("additionalVolumeMounts").is_none());
    }

    #[test]
    fn additional_volume_validation_rejects_unknown_volume_and_managed_collisions() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant
            .spec
            .additional_volume_mounts
            .push(corev1::VolumeMount {
                name: "missing".to_string(),
                mount_path: "/etc/rustfs/custom".to_string(),
                ..Default::default()
            });
        let error = tenant
            .validate_additional_volumes()
            .expect_err("unknown volume reference should be rejected");
        assert!(matches!(
            error,
            crate::types::error::Error::InvalidAdditionalVolumeSpec { message, .. }
                if message.contains("not declared in spec.additionalVolumes")
        ));

        tenant.spec.additional_volume_mounts.clear();
        tenant.spec.additional_volumes.push(corev1::Volume {
            name: "vol-0".to_string(),
            empty_dir: Some(corev1::EmptyDirVolumeSource::default()),
            ..Default::default()
        });
        let error = tenant
            .validate_additional_volumes()
            .expect_err("data volume name collision should be rejected");
        assert!(matches!(
            error,
            crate::types::error::Error::InvalidAdditionalVolumeSpec { message, .. }
                if message.contains("operator-managed volume")
        ));
    }

    #[test]
    fn additional_volume_validation_rejects_relative_and_managed_mount_paths() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.additional_volumes.push(corev1::Volume {
            name: "custom".to_string(),
            empty_dir: Some(corev1::EmptyDirVolumeSource::default()),
            ..Default::default()
        });
        tenant
            .spec
            .additional_volume_mounts
            .push(corev1::VolumeMount {
                name: "custom".to_string(),
                mount_path: "relative/path".to_string(),
                ..Default::default()
            });
        let error = tenant
            .validate_additional_volumes()
            .expect_err("relative mount path should be rejected");
        assert!(matches!(
            error,
            crate::types::error::Error::InvalidAdditionalVolumeSpec { message, .. }
                if message.contains("must be absolute")
        ));

        tenant.spec.additional_volume_mounts[0].mount_path = "/data/rustfs0".to_string();
        let error = tenant
            .validate_additional_volumes()
            .expect_err("data mount path collision should be rejected");
        assert!(matches!(
            error,
            crate::types::error::Error::InvalidAdditionalVolumeSpec { message, .. }
                if message.contains("operator-managed mount")
        ));
    }

    #[test]
    fn additional_volume_validation_rejects_parent_and_equivalent_mount_paths() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.additional_volumes = vec![
            corev1::Volume {
                name: "first".to_string(),
                empty_dir: Some(corev1::EmptyDirVolumeSource::default()),
                ..Default::default()
            },
            corev1::Volume {
                name: "second".to_string(),
                empty_dir: Some(corev1::EmptyDirVolumeSource::default()),
                ..Default::default()
            },
        ];
        tenant.spec.additional_volume_mounts = vec![corev1::VolumeMount {
            name: "first".to_string(),
            mount_path: "/etc/rustfs/../custom".to_string(),
            ..Default::default()
        }];

        let error = tenant
            .validate_additional_volumes()
            .expect_err("parent path components should be rejected");
        assert!(matches!(
            error,
            crate::types::error::Error::InvalidAdditionalVolumeSpec { message, .. }
                if message.contains("must not contain '..'")
        ));

        tenant.spec.additional_volume_mounts = vec![
            corev1::VolumeMount {
                name: "first".to_string(),
                mount_path: "/etc/rustfs/custom".to_string(),
                ..Default::default()
            },
            corev1::VolumeMount {
                name: "second".to_string(),
                mount_path: "/etc//rustfs/./custom/".to_string(),
                ..Default::default()
            },
        ];

        let error = tenant
            .validate_additional_volumes()
            .expect_err("equivalent mount paths should be rejected");
        assert!(matches!(
            error,
            crate::types::error::Error::InvalidAdditionalVolumeSpec { message, .. }
                if message.contains("duplicate or equivalent mountPath")
        ));
    }

    #[test]
    fn additional_volume_validation_rejects_managed_mount_ancestors_and_descendants() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.oidc = Some(OidcConfig {
            extra_ca_cert_secret_ref: Some(OidcExtraCaCertSecretRef {
                name: "validated-ca".to_string(),
                key: "ca.crt".to_string(),
            }),
        });
        tenant.spec.additional_volumes.push(corev1::Volume {
            name: "custom".to_string(),
            empty_dir: Some(corev1::EmptyDirVolumeSource::default()),
            ..Default::default()
        });
        tenant
            .spec
            .additional_volume_mounts
            .push(corev1::VolumeMount {
                name: "custom".to_string(),
                mount_path: "/var/run/rustfs/oidc-extra-ca/ca.pem".to_string(),
                sub_path: Some("ca.pem".to_string()),
                ..Default::default()
            });

        let error = tenant
            .validate_additional_volumes()
            .expect_err("an OIDC CA file override should be rejected");
        assert!(matches!(
            error,
            crate::types::error::Error::InvalidAdditionalVolumeSpec { message, .. }
                if message.contains("overlaps operator-managed mount '/var/run/rustfs/oidc-extra-ca'")
        ));

        tenant.spec.additional_volume_mounts[0].mount_path = "/data".to_string();
        tenant.spec.additional_volume_mounts[0].sub_path = None;
        let error = tenant
            .validate_additional_volumes()
            .expect_err("a data mount ancestor should be rejected");
        assert!(matches!(
            error,
            crate::types::error::Error::InvalidAdditionalVolumeSpec { message, .. }
                if message.contains("overlaps operator-managed mount '/data/rustfs0'")
        ));

        tenant.spec.additional_volume_mounts[0].mount_path =
            "/var/run/rustfs/oidc-extra-ca-backup".to_string();
        tenant
            .validate_additional_volumes()
            .expect("a similarly named sibling path should remain valid");
    }

    #[test]
    fn additional_volume_order_does_not_trigger_statefulset_update() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.additional_volumes = vec![
            corev1::Volume {
                name: "second".to_string(),
                empty_dir: Some(corev1::EmptyDirVolumeSource::default()),
                ..Default::default()
            },
            corev1::Volume {
                name: "first".to_string(),
                empty_dir: Some(corev1::EmptyDirVolumeSource::default()),
                ..Default::default()
            },
        ];
        tenant.spec.additional_volume_mounts = vec![
            corev1::VolumeMount {
                name: "second".to_string(),
                mount_path: "/etc/rustfs/second".to_string(),
                ..Default::default()
            },
            corev1::VolumeMount {
                name: "first".to_string(),
                mount_path: "/etc/rustfs/first".to_string(),
                ..Default::default()
            },
        ];
        let pool = &tenant.spec.pools[0];
        let statefulset = tenant
            .new_statefulset(pool)
            .expect("additional volumes should render");

        tenant.spec.additional_volumes.reverse();
        tenant.spec.additional_volume_mounts.reverse();

        assert!(
            !tenant
                .statefulset_needs_update(&statefulset, pool)
                .expect("reordered map lists should compare")
        );
    }

    #[test]
    fn additional_volume_and_mount_changes_trigger_statefulset_update() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.additional_volumes.push(corev1::Volume {
            name: "custom-ca".to_string(),
            secret: Some(corev1::SecretVolumeSource {
                secret_name: Some("custom-ca".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        });
        tenant
            .spec
            .additional_volume_mounts
            .push(corev1::VolumeMount {
                name: "custom-ca".to_string(),
                mount_path: "/etc/rustfs/custom-ca".to_string(),
                ..Default::default()
            });
        let pool = &tenant.spec.pools[0];
        let statefulset = tenant
            .new_statefulset(pool)
            .expect("additional volume should render");

        tenant.spec.additional_volumes[0]
            .secret
            .as_mut()
            .unwrap()
            .secret_name = Some("rotated-ca".to_string());
        assert!(
            tenant
                .statefulset_needs_update(&statefulset, pool)
                .expect("additional volume source should compare")
        );

        tenant.spec.additional_volumes[0]
            .secret
            .as_mut()
            .unwrap()
            .secret_name = Some("custom-ca".to_string());
        tenant.spec.additional_volume_mounts[0].mount_path = "/etc/rustfs/rotated-ca".to_string();
        assert!(
            tenant
                .statefulset_needs_update(&statefulset, pool)
                .expect("additional volume mount should compare")
        );
    }

    #[test]
    fn cert_manager_tls_statefulset_maps_secret_to_rustfs_tls_files() {
        let tenant = crate::tests::create_test_tenant(None, None);
        let pool = &tenant.spec.pools[0];

        let statefulset = tenant
            .new_statefulset_with_tls_plan(pool, &tls_plan("sha256:test"))
            .expect("Should create StatefulSet with TLS");

        let template = statefulset.spec.unwrap().template;
        let annotations = template.metadata.unwrap().annotations.unwrap();
        assert_eq!(
            annotations.get("operator.rustfs.com/tls-hash"),
            Some(&"sha256:test".to_string())
        );

        let pod_spec = template.spec.unwrap();
        let volumes = pod_spec.volumes.unwrap_or_default();
        assert!(
            volumes
                .iter()
                .any(|volume| volume.name == "rustfs-tls-server")
        );
        let server_volume = volumes
            .iter()
            .find(|volume| volume.name == "rustfs-tls-server")
            .expect("TLS server volume should exist");
        let projected_items = server_volume
            .projected
            .as_ref()
            .and_then(|projected| projected.sources.as_ref())
            .expect("TLS server volume should be projected")
            .iter()
            .flat_map(|source| {
                source
                    .secret
                    .as_ref()
                    .and_then(|secret| secret.items.as_ref())
                    .into_iter()
                    .flatten()
            })
            .map(|item| (item.key.as_str(), item.path.as_str()))
            .collect::<Vec<_>>();
        assert!(projected_items.contains(&("tls.crt", "rustfs_cert.pem")));
        assert!(projected_items.contains(&("tls.key", "rustfs_key.pem")));
        assert!(projected_items.contains(&("ca.crt", "ca.crt")));

        let container = &pod_spec.containers[0];
        let env = container.env.as_ref().expect("TLS env should be present");
        assert!(env.iter().any(|var| {
            var.name == "RUSTFS_TLS_PATH" && var.value.as_deref() == Some("/var/run/rustfs/tls")
        }));
        assert!(env.iter().any(|var| {
            var.name == "RUSTFS_VOLUMES"
                && var
                    .value
                    .as_deref()
                    .is_some_and(|value| value.starts_with("https://"))
        }));

        let mounts = container
            .volume_mounts
            .as_ref()
            .expect("TLS volume mounts should be present");
        assert!(mounts.iter().any(|mount| {
            mount.name == "rustfs-tls-server"
                && mount.mount_path == "/var/run/rustfs/tls"
                && mount.sub_path.is_none()
        }));

        assert_eq!(
            container
                .readiness_probe
                .as_ref()
                .and_then(|probe| probe.http_get.as_ref())
                .and_then(|http_get| http_get.scheme.as_deref()),
            Some("HTTPS")
        );
        assert_eq!(
            container.termination_message_policy.as_deref(),
            Some("FallbackToLogsOnError")
        );
    }

    #[test]
    fn single_node_single_disk_statefulset_uses_local_rustfs_volume() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.pools[0].servers = 1;
        tenant.spec.pools[0].persistence.volumes_per_server = 1;
        let pool = &tenant.spec.pools[0];

        let statefulset = tenant
            .new_statefulset(pool)
            .expect("Should create StatefulSet for single-node single-disk");

        let pod_spec = statefulset.spec.unwrap().template.spec.unwrap();
        let container = &pod_spec.containers[0];
        assert_eq!(
            env_value(container, "RUSTFS_VOLUMES"),
            Some("/data/rustfs0")
        );
        assert_eq!(
            container
                .volume_mounts
                .as_ref()
                .expect("data mount should be present")
                .iter()
                .filter(|mount| mount.mount_path == "/data/rustfs0")
                .count(),
            1
        );
    }

    #[test]
    fn local_kms_default_key_directory_uses_data_pvc_subdirectory() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.pools[0].servers = 1;
        tenant.spec.encryption = Some(EncryptionConfig {
            enabled: true,
            backend: KmsBackendType::Local,
            ..Default::default()
        });
        let pool = &tenant.spec.pools[0];

        let statefulset = tenant
            .new_statefulset(pool)
            .expect("Should create StatefulSet with Local KMS");

        let pod_spec = statefulset.spec.unwrap().template.spec.unwrap();
        let container = &pod_spec.containers[0];
        assert_eq!(
            env_value(container, "RUSTFS_KMS_KEY_DIR"),
            Some("/data/rustfs0/.kms-keys")
        );
        assert_eq!(env_value(container, "RUSTFS_KMS_LOCAL_KEY_DIR"), None);
        assert!(
            container
                .volume_mounts
                .as_ref()
                .expect("data mount should be present")
                .iter()
                .any(|mount| mount.mount_path == "/data/rustfs0")
        );
    }

    #[test]
    fn local_kms_default_key_directory_uses_custom_persistence_path() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.pools[0].servers = 1;
        tenant.spec.pools[0].persistence.path = Some("/mnt/rustfs".to_string());
        tenant.spec.encryption = Some(EncryptionConfig {
            enabled: true,
            backend: KmsBackendType::Local,
            ..Default::default()
        });
        let pool = &tenant.spec.pools[0];

        let statefulset = tenant
            .new_statefulset(pool)
            .expect("Should create StatefulSet with Local KMS");

        let pod_spec = statefulset.spec.unwrap().template.spec.unwrap();
        let container = &pod_spec.containers[0];
        assert_eq!(
            env_value(container, "RUSTFS_KMS_KEY_DIR"),
            Some("/mnt/rustfs/rustfs0/.kms-keys")
        );
        assert!(
            container
                .volume_mounts
                .as_ref()
                .expect("data mount should be present")
                .iter()
                .any(|mount| mount.mount_path == "/mnt/rustfs/rustfs0")
        );
    }

    #[test]
    fn local_kms_custom_key_directory_is_rendered_unchanged() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.pools[0].servers = 1;
        tenant.spec.encryption = Some(EncryptionConfig {
            enabled: true,
            backend: KmsBackendType::Local,
            local: Some(LocalKmsConfig {
                key_directory: Some("/data/rustfs0/custom-kms".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        });
        let pool = &tenant.spec.pools[0];

        let statefulset = tenant
            .new_statefulset(pool)
            .expect("Should create StatefulSet with Local KMS");

        let container = &statefulset.spec.unwrap().template.spec.unwrap().containers[0];
        assert_eq!(
            env_value(container, "RUSTFS_KMS_KEY_DIR"),
            Some("/data/rustfs0/custom-kms")
        );
        assert_eq!(env_value(container, "RUSTFS_KMS_LOCAL_KEY_DIR"), None);
    }

    #[test]
    fn local_kms_master_key_secret_ref_is_rendered() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.pools[0].servers = 1;
        tenant.spec.encryption = Some(EncryptionConfig {
            enabled: true,
            backend: KmsBackendType::Local,
            local: Some(LocalKmsConfig {
                master_key_secret_ref: Some(local_master_key_selector()),
                ..Default::default()
            }),
            ..Default::default()
        });
        let pool = &tenant.spec.pools[0];

        let statefulset = tenant
            .new_statefulset(pool)
            .expect("Should create StatefulSet with Local KMS");

        let container = &statefulset.spec.unwrap().template.spec.unwrap().containers[0];
        let master_key_env = container
            .env
            .as_ref()
            .expect("env should be rendered")
            .iter()
            .find(|var| var.name == "RUSTFS_KMS_LOCAL_MASTER_KEY")
            .expect("local master key env should be rendered");
        let selector = master_key_env
            .value_from
            .as_ref()
            .and_then(|source| source.secret_key_ref.as_ref())
            .expect("local master key should come from Secret key ref");

        assert_eq!(selector.name, "local-kms-master-key");
        assert_eq!(selector.key, "local-master-key");
        assert_eq!(selector.optional, Some(false));
    }

    #[test]
    fn local_kms_allow_insecure_dev_defaults_is_explicitly_rendered() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.pools[0].servers = 1;
        tenant.spec.encryption = Some(EncryptionConfig {
            enabled: true,
            backend: KmsBackendType::Local,
            local: Some(LocalKmsConfig {
                allow_insecure_dev_defaults: true,
                ..Default::default()
            }),
            ..Default::default()
        });
        let pool = &tenant.spec.pools[0];

        let statefulset = tenant
            .new_statefulset(pool)
            .expect("Should create StatefulSet with Local KMS");

        let container = &statefulset.spec.unwrap().template.spec.unwrap().containers[0];
        assert_eq!(
            env_value(container, "RUSTFS_KMS_ALLOW_INSECURE_DEV_DEFAULTS"),
            Some("true")
        );
        assert_eq!(env_value(container, "RUSTFS_KMS_LOCAL_MASTER_KEY"), None);
    }

    #[test]
    fn local_kms_statefulset_keeps_operator_managed_env_when_spec_env_conflicts() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.pools[0].servers = 1;
        tenant.spec.encryption = Some(EncryptionConfig {
            enabled: true,
            backend: KmsBackendType::Local,
            ..Default::default()
        });
        tenant.spec.env = vec![
            corev1::EnvVar {
                name: "RUSTFS_KMS_KEY_DIR".to_string(),
                value: Some("/data/kms-keys".to_string()),
                ..Default::default()
            },
            corev1::EnvVar {
                name: "RUSTFS_KMS_LOCAL_KEY_DIR".to_string(),
                value: Some("/data/kms-keys".to_string()),
                ..Default::default()
            },
            corev1::EnvVar {
                name: "RUSTFS_KMS_BACKEND".to_string(),
                value: Some("vault".to_string()),
                ..Default::default()
            },
            corev1::EnvVar {
                name: "CUSTOM_USER_ENV".to_string(),
                value: Some("kept".to_string()),
                ..Default::default()
            },
        ];
        let pool = &tenant.spec.pools[0];

        let statefulset = tenant
            .new_statefulset(pool)
            .expect("Should create StatefulSet with Local KMS");
        let pod_spec = statefulset.spec.unwrap().template.spec.unwrap();
        let container = &pod_spec.containers[0];
        let env = container.env.as_ref().expect("env should be rendered");

        assert_eq!(
            env.iter()
                .filter(|var| var.name == "RUSTFS_KMS_KEY_DIR")
                .count(),
            1
        );
        assert_eq!(
            env_value(container, "RUSTFS_KMS_KEY_DIR"),
            Some("/data/rustfs0/.kms-keys")
        );
        assert_eq!(env_value(container, "RUSTFS_KMS_LOCAL_KEY_DIR"), None);
        assert_eq!(env_value(container, "RUSTFS_KMS_BACKEND"), Some("local"));
        assert_eq!(env_value(container, "CUSTOM_USER_ENV"), Some("kept"));
    }

    #[test]
    fn statefulset_drops_reserved_kms_env_even_when_encryption_is_disabled() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.encryption = None;
        tenant.spec.env = vec![
            corev1::EnvVar {
                name: "RUSTFS_KMS_LOCAL_MASTER_KEY".to_string(),
                value: Some("secret".to_string()),
                ..Default::default()
            },
            corev1::EnvVar {
                name: "CUSTOM_USER_ENV".to_string(),
                value: Some("kept".to_string()),
                ..Default::default()
            },
        ];
        let pool = &tenant.spec.pools[0];

        let statefulset = tenant
            .new_statefulset(pool)
            .expect("Should create StatefulSet");
        let pod_spec = statefulset.spec.unwrap().template.spec.unwrap();
        let container = &pod_spec.containers[0];

        assert_eq!(env_value(container, "RUSTFS_KMS_LOCAL_MASTER_KEY"), None);
        assert_eq!(env_value(container, "CUSTOM_USER_ENV"), Some("kept"));
    }

    #[test]
    fn local_kms_implicit_default_migration_from_legacy_dir_is_blocked() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.pools[0].servers = 1;
        tenant.spec.encryption = Some(EncryptionConfig {
            enabled: true,
            backend: KmsBackendType::Local,
            ..Default::default()
        });
        let pool = &tenant.spec.pools[0];
        let mut existing = tenant
            .new_statefulset(pool)
            .expect("Should create StatefulSet with Local KMS");
        let container = existing
            .spec
            .as_mut()
            .expect("StatefulSet should have spec")
            .template
            .spec
            .as_mut()
            .expect("Pod template should have spec")
            .containers
            .first_mut()
            .expect("Container should exist");
        set_env_value(container, "RUSTFS_KMS_KEY_DIR", "/data/kms-keys");
        set_env_value(container, "RUSTFS_KMS_LOCAL_KEY_DIR", "/data/kms-keys");

        let err = tenant
            .validate_statefulset_update(&existing, pool)
            .expect_err("implicit Local KMS default migration should be blocked");

        assert!(
            matches!(err, crate::types::error::Error::KmsMigrationBlocked { message, .. }
                if message.contains("/data/kms-keys")
                    && message.contains("/data/rustfs0/.kms-keys")
                    && message.contains("spec.encryption.local.keyDirectory"))
        );
    }

    #[test]
    fn local_kms_implicit_default_migration_detects_duplicate_legacy_env() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.pools[0].servers = 1;
        tenant.spec.encryption = Some(EncryptionConfig {
            enabled: true,
            backend: KmsBackendType::Local,
            ..Default::default()
        });
        let pool = &tenant.spec.pools[0];
        let mut existing = tenant
            .new_statefulset(pool)
            .expect("Should create StatefulSet with Local KMS");
        let container = existing
            .spec
            .as_mut()
            .expect("StatefulSet should have spec")
            .template
            .spec
            .as_mut()
            .expect("Pod template should have spec")
            .containers
            .first_mut()
            .expect("Container should exist");
        container
            .env
            .as_mut()
            .expect("container should have environment variables")
            .insert(
                0,
                corev1::EnvVar {
                    name: "RUSTFS_KMS_KEY_DIR".to_string(),
                    value: Some("/data/rustfs0/custom-old-env".to_string()),
                    ..Default::default()
                },
            );
        set_env_value(container, "RUSTFS_KMS_LOCAL_KEY_DIR", "/data/kms-keys");

        let err = tenant
            .validate_statefulset_update(&existing, pool)
            .expect_err("duplicate legacy Local KMS env should still be blocked");

        assert!(matches!(
            err,
            crate::types::error::Error::KmsMigrationBlocked { .. }
        ));
    }

    #[test]
    fn local_kms_explicit_key_directory_allows_user_controlled_migration() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.pools[0].servers = 1;
        tenant.spec.encryption = Some(EncryptionConfig {
            enabled: true,
            backend: KmsBackendType::Local,
            ..Default::default()
        });
        let mut existing = tenant
            .new_statefulset(&tenant.spec.pools[0])
            .expect("Should create StatefulSet with Local KMS");
        let container = existing
            .spec
            .as_mut()
            .expect("StatefulSet should have spec")
            .template
            .spec
            .as_mut()
            .expect("Pod template should have spec")
            .containers
            .first_mut()
            .expect("Container should exist");
        set_env_value(container, "RUSTFS_KMS_KEY_DIR", "/data/kms-keys");
        set_env_value(container, "RUSTFS_KMS_LOCAL_KEY_DIR", "/data/kms-keys");

        tenant.spec.encryption = Some(EncryptionConfig {
            enabled: true,
            backend: KmsBackendType::Local,
            local: Some(LocalKmsConfig {
                key_directory: Some("/data/rustfs0/.kms-keys".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        });
        let pool = &tenant.spec.pools[0];

        tenant
            .validate_statefulset_update(&existing, pool)
            .expect("explicit Local KMS keyDirectory should allow user-controlled rollout");
    }

    #[test]
    fn mixed_pool_single_node_single_disk_rejects_statefulset_generation() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.pools[0].servers = 1;
        tenant.spec.pools[0].persistence.volumes_per_server = 1;
        let mut second_pool = tenant.spec.pools[0].clone();
        second_pool.name = "pool-1".to_string();
        second_pool.servers = 2;
        tenant.spec.pools.push(second_pool);

        for pool in &tenant.spec.pools {
            let error = tenant
                .new_statefulset(pool)
                .expect_err("invalid topology must not render workloads for either pool");
            assert!(
                matches!(error, crate::types::error::Error::InvalidPoolSpec { message, .. }
                if message.contains("pool-0") && message.contains("at least two storage endpoints"))
            );
        }
    }

    #[test]
    fn rustfs_pool_volume_spec_uses_custom_cluster_domain() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.metadata.name = Some("prod-rustfs".to_string());
        tenant.spec.pools[0].name = "mse-nvme-500".to_string();
        tenant.spec.pools[0].servers = 3;
        tenant.spec.pools[0].persistence.volumes_per_server = 1;
        let pool = &tenant.spec.pools[0];

        let volume_spec = tenant.rustfs_pool_volume_spec(pool, "https", "mse", "k8s.mse.cloud");

        assert_eq!(
            volume_spec,
            "https://prod-rustfs-mse-nvme-500-{0...2}.prod-rustfs-hl.mse.svc.k8s.mse.cloud:9000/data/rustfs{0...0}"
        );
    }

    #[test]
    fn tls_statefulset_keeps_operator_managed_env_when_spec_env_conflicts() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.env = vec![
            corev1::EnvVar {
                name: "RUSTFS_TLS_PATH".to_string(),
                value: Some("/wrong/tls".to_string()),
                ..Default::default()
            },
            corev1::EnvVar {
                name: "RUSTFS_VOLUMES".to_string(),
                value: Some("http://wrong.example/rustfs0".to_string()),
                ..Default::default()
            },
            corev1::EnvVar {
                name: "RUSTFS_TRUST_SYSTEM_CA".to_string(),
                value: Some("false".to_string()),
                ..Default::default()
            },
            corev1::EnvVar {
                name: "RUSTFS_TRUST_LEAF_CERT_AS_CA".to_string(),
                value: Some("false".to_string()),
                ..Default::default()
            },
            corev1::EnvVar {
                name: "RUSTFS_SERVER_MTLS_ENABLE".to_string(),
                value: Some("false".to_string()),
                ..Default::default()
            },
            corev1::EnvVar {
                name: "CUSTOM_USER_ENV".to_string(),
                value: Some("kept".to_string()),
                ..Default::default()
            },
        ];
        let pool = &tenant.spec.pools[0];
        let plan = TlsPlan::rollout(
            "/var/run/rustfs/tls".to_string(),
            "sha256:reserved-env".to_string(),
            "server-tls".to_string(),
            Some("ca.crt".to_string()),
            None,
            Some(SecretKeyReference {
                name: "client-ca".to_string(),
                key: "ca.crt".to_string(),
            }),
            true,
            true,
            true,
            None,
        );

        let statefulset = tenant
            .new_statefulset_with_tls_plan(pool, &plan)
            .expect("Should create StatefulSet with TLS");

        let container = &statefulset
            .spec
            .as_ref()
            .expect("StatefulSet should have spec")
            .template
            .spec
            .as_ref()
            .expect("Pod template should have spec")
            .containers[0];
        let env = container.env.as_ref().expect("TLS env should be present");
        for name in [
            "RUSTFS_TLS_PATH",
            "RUSTFS_VOLUMES",
            "RUSTFS_TRUST_SYSTEM_CA",
            "RUSTFS_TRUST_LEAF_CERT_AS_CA",
            "RUSTFS_SERVER_MTLS_ENABLE",
        ] {
            assert_eq!(
                env.iter().filter(|var| var.name == name).count(),
                1,
                "reserved env var {name} should appear exactly once"
            );
        }
        assert_eq!(
            env_value(container, "RUSTFS_TLS_PATH"),
            Some("/var/run/rustfs/tls")
        );
        assert!(
            env_value(container, "RUSTFS_VOLUMES")
                .is_some_and(|value| value.starts_with("https://") && !value.contains("wrong"))
        );
        assert_eq!(env_value(container, "RUSTFS_TRUST_SYSTEM_CA"), Some("true"));
        assert_eq!(
            env_value(container, "RUSTFS_TRUST_LEAF_CERT_AS_CA"),
            Some("true")
        );
        assert_eq!(
            env_value(container, "RUSTFS_SERVER_MTLS_ENABLE"),
            Some("true")
        );
        assert_eq!(env_value(container, "CUSTOM_USER_ENV"), Some("kept"));
    }

    #[test]
    fn pod_annotations_reach_every_pool_and_preserve_the_tls_hash() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        let mut second_pool = tenant.spec.pools[0].clone();
        second_pool.name = "pool-1".to_owned();
        tenant.spec.pools.push(second_pool);

        let runtime_key = "io.kubernetes.cri-o.TrySkipVolumeSELinuxLabel";
        tenant.spec.pod_annotations = Some(
            [
                (runtime_key.to_owned(), "true".to_owned()),
                (TLS_HASH_ANNOTATION.to_owned(), "user-value".to_owned()),
            ]
            .into(),
        );
        for pool in &tenant.spec.pools {
            for (plan, expected_hash) in [
                (TlsPlan::disabled(), None),
                (tls_plan("sha256:cert"), Some("sha256:cert")),
            ] {
                let sts = tenant.new_statefulset_with_tls_plan(pool, &plan).unwrap();
                let metadata = sts.spec.unwrap().template.metadata.unwrap();
                let annotations = metadata.annotations.unwrap();
                assert_eq!(
                    annotations.get(runtime_key).map(String::as_str),
                    Some("true")
                );
                assert_eq!(
                    annotations.get(TLS_HASH_ANNOTATION).map(String::as_str),
                    expected_hash
                );
            }
        }
    }

    #[test]
    fn pod_annotations_adopt_matching_keys_and_ignore_unrelated_template_annotations() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        let key = "example.com/declared";
        tenant.spec.pod_annotations = Some([(key.into(), "same".into())].into());
        let pool = &tenant.spec.pools[0];
        let mut sts = tenant.new_statefulset(pool).unwrap();
        sts.spec
            .as_mut()
            .unwrap()
            .template
            .metadata
            .as_mut()
            .unwrap()
            .annotations
            .as_mut()
            .unwrap()
            .insert("example.com/external".into(), "keep".into());
        let mut manager = serde_json::json!({
            "manager": "kubectl-patch", "operation": "Update", "fieldsType": "FieldsV1",
            "fieldsV1": {"f:spec": {"f:template": {"f:metadata": {"f:annotations": {"f:example.com/declared": {}}}}}}
        });
        sts.metadata.managed_fields =
            Some(serde_json::from_value(serde_json::json!([manager])).unwrap());
        assert!(tenant.statefulset_needs_update(&sts, pool).unwrap());
        manager["manager"] = "rustfs-operator".into();
        manager["operation"] = "Apply".into();
        sts.metadata.managed_fields =
            Some(serde_json::from_value(serde_json::json!([manager])).unwrap());
        assert!(!tenant.statefulset_needs_update(&sts, pool).unwrap());
    }

    #[test]
    fn pod_annotations_trigger_updates_on_add_change_and_removal() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        let pool = &tenant.spec.pools[0];
        let mut current = tenant.new_statefulset(pool).unwrap();
        let key = "example.com/revision";

        for value in [Some("one"), Some("two"), None] {
            tenant.spec.pod_annotations = value.map(|v| [(key.to_owned(), v.to_owned())].into());
            assert!(tenant.statefulset_needs_update(&current, pool).unwrap());
            current = tenant.new_statefulset(pool).unwrap();
            let metadata = current
                .spec
                .as_ref()
                .unwrap()
                .template
                .metadata
                .as_ref()
                .unwrap();
            assert_eq!(
                metadata.annotations.as_ref().map(|a| a[key].as_str()),
                value
            );
            assert!(!tenant.statefulset_needs_update(&current, pool).unwrap());
        }

        tenant.spec.pod_annotations = Some(Default::default());
        assert!(!tenant.statefulset_needs_update(&current, pool).unwrap());
    }

    #[test]
    fn tls_hash_annotation_change_triggers_statefulset_update() {
        let tenant = crate::tests::create_test_tenant(None, None);
        let pool = &tenant.spec.pools[0];
        let statefulset = tenant
            .new_statefulset_with_tls_plan(pool, &tls_plan("sha256:old"))
            .expect("Should create StatefulSet with TLS");

        let needs_update = tenant
            .statefulset_needs_update_with_tls_plan(&statefulset, pool, &tls_plan("sha256:new"))
            .expect("Should compare StatefulSet");

        assert!(needs_update, "TLS hash change should roll the pod template");
    }

    #[test]
    fn mtls_tls_plan_switches_probes_and_triggers_statefulset_update() {
        let tenant = crate::tests::create_test_tenant(None, None);
        let pool = &tenant.spec.pools[0];
        let base_plan = tls_plan("sha256:same");
        let mut mtls_plan = base_plan.clone();
        mtls_plan.mtls_enabled = true;

        let base_sts = tenant
            .new_statefulset_with_tls_plan(pool, &base_plan)
            .expect("Should create StatefulSet with base TLS");
        let mtls_sts = tenant
            .new_statefulset_with_tls_plan(pool, &mtls_plan)
            .expect("Should create StatefulSet with mTLS");

        let container = &mtls_sts
            .spec
            .as_ref()
            .expect("StatefulSet should have spec")
            .template
            .spec
            .as_ref()
            .expect("Pod template should have spec")
            .containers[0];
        assert!(
            container
                .liveness_probe
                .as_ref()
                .and_then(|probe| probe.tcp_socket.as_ref())
                .is_some()
        );
        assert!(
            container
                .startup_probe
                .as_ref()
                .and_then(|probe| probe.tcp_socket.as_ref())
                .is_some()
        );
        let readiness_probe = container
            .readiness_probe
            .as_ref()
            .expect("mTLS readiness probe should be set");
        assert!(readiness_probe.tcp_socket.is_none());
        let command = readiness_probe
            .exec
            .as_ref()
            .and_then(|exec| exec.command.as_ref())
            .expect("default mTLS readiness probe should use exec");
        assert!(command.iter().any(|arg| arg == "curl"));
        assert!(
            command
                .windows(2)
                .any(|w| w == ["--cert", "/var/run/rustfs/tls/client_cert.pem"])
        );
        assert!(
            command
                .windows(2)
                .any(|w| w == ["--key", "/var/run/rustfs/tls/client_key.pem"])
        );
        assert!(
            command
                .windows(2)
                .any(|w| w == ["--cacert", "/var/run/rustfs/tls/ca.crt"])
        );
        assert!(command.windows(2).any(|w| w
            == [
                "--resolve",
                "test-tenant-hl.default.svc.cluster.local:9000:127.0.0.1"
            ]));
        assert_eq!(
            command.last().map(String::as_str),
            Some("https://test-tenant-hl.default.svc.cluster.local:9000/health/ready")
        );
        assert!(!command.iter().any(|arg| arg == "--insecure" || arg == "-k"));

        let needs_update = tenant
            .statefulset_needs_update_with_tls_plan(&base_sts, pool, &mtls_plan)
            .expect("Should compare StatefulSet");
        assert!(
            needs_update,
            "enabling mTLS probes should trigger StatefulSet update"
        );

        let mut rustfs_override_tenant = tenant.clone();
        rustfs_override_tenant.spec.env.push(corev1::EnvVar {
            name: crate::types::v1alpha1::tenant::helper::TENANT_MTLS_READINESS_PROBE_ENV
                .to_string(),
            value: Some("rustfs".to_string()),
            ..Default::default()
        });
        let rustfs_override_sts = rustfs_override_tenant
            .new_statefulset_with_tls_plan(pool, &mtls_plan)
            .expect("Should create StatefulSet with rustfs mTLS readiness override");
        let rustfs_command = rustfs_override_sts
            .spec
            .as_ref()
            .expect("StatefulSet should have spec")
            .template
            .spec
            .as_ref()
            .expect("Pod template should have spec")
            .containers[0]
            .readiness_probe
            .as_ref()
            .and_then(|probe| probe.exec.as_ref())
            .and_then(|exec| exec.command.as_ref())
            .expect("TENANT_MTLS_READINESS_PROBE=rustfs should use exec");
        assert_eq!(
            rustfs_command,
            &[
                "rustfs",
                "health",
                "--ready",
                "--insecure",
                "--timeout",
                "2",
            ]
        );

        let mut alias_override_tenant = tenant.clone();
        alias_override_tenant.spec.env.push(corev1::EnvVar {
            name: crate::types::v1alpha1::tenant::helper::RUSTFS_MTLS_READINESS_PROBE_ENV
                .to_string(),
            value: Some("rustfs".to_string()),
            ..Default::default()
        });
        let alias_override_sts = alias_override_tenant
            .new_statefulset_with_tls_plan(pool, &mtls_plan)
            .expect("Should create StatefulSet with RUSTFS_MTLS_READINESS_PROBE=rustfs");
        let alias_command = alias_override_sts
            .spec
            .as_ref()
            .expect("StatefulSet should have spec")
            .template
            .spec
            .as_ref()
            .expect("Pod template should have spec")
            .containers[0]
            .readiness_probe
            .as_ref()
            .and_then(|probe| probe.exec.as_ref())
            .and_then(|exec| exec.command.as_ref())
            .expect("RUSTFS_MTLS_READINESS_PROBE=rustfs should use exec");
        assert_eq!(alias_command, rustfs_command);

        let mut exec_override_tenant = tenant.clone();
        exec_override_tenant.spec.env.push(corev1::EnvVar {
            name: crate::types::v1alpha1::tenant::helper::TENANT_MTLS_READINESS_PROBE_ENV
                .to_string(),
            value: Some("exec".to_string()),
            ..Default::default()
        });
        let exec_override_sts = exec_override_tenant
            .new_statefulset_with_tls_plan(pool, &mtls_plan)
            .expect("Should create StatefulSet with exec mTLS readiness override");
        let exec_command = exec_override_sts
            .spec
            .as_ref()
            .expect("StatefulSet should have spec")
            .template
            .spec
            .as_ref()
            .expect("Pod template should have spec")
            .containers[0]
            .readiness_probe
            .as_ref()
            .and_then(|probe| probe.exec.as_ref())
            .and_then(|exec| exec.command.as_ref())
            .expect("TENANT_MTLS_READINESS_PROBE=exec should use curl exec");
        assert_eq!(exec_command, command);

        for tcp_value in ["tcp", "tcpSocket"] {
            let mut tcp_override_tenant = tenant.clone();
            tcp_override_tenant.spec.env.push(corev1::EnvVar {
                name: crate::types::v1alpha1::tenant::helper::TENANT_MTLS_READINESS_PROBE_ENV
                    .to_string(),
                value: Some(tcp_value.to_string()),
                ..Default::default()
            });
            let tcp_override_sts = tcp_override_tenant
                .new_statefulset_with_tls_plan(pool, &mtls_plan)
                .expect("Should create StatefulSet with TCP mTLS readiness override");
            let tcp_override_container = &tcp_override_sts
                .spec
                .as_ref()
                .expect("StatefulSet should have spec")
                .template
                .spec
                .as_ref()
                .expect("Pod template should have spec")
                .containers[0];
            assert!(
                tcp_override_container
                    .readiness_probe
                    .as_ref()
                    .and_then(|probe| probe.tcp_socket.as_ref())
                    .is_some(),
                "TENANT_MTLS_READINESS_PROBE={tcp_value} should switch readinessProbe to tcpSocket"
            );
            assert!(
                tcp_override_container
                    .readiness_probe
                    .as_ref()
                    .and_then(|probe| probe.exec.as_ref())
                    .is_none()
            );
        }
    }

    #[test]
    fn mtls_strict_rustfs_readiness_uses_the_headless_name_and_local_listen_address() {
        use crate::types::v1alpha1::network::{IpFamily, NetworkConfig};
        use crate::types::v1alpha1::tenant::helper::TENANT_MTLS_READINESS_PROBE_ENV;

        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.env.push(corev1::EnvVar {
            name: TENANT_MTLS_READINESS_PROBE_ENV.to_string(),
            value: Some("rustfs-strict".to_string()),
            ..Default::default()
        });
        let mut tls_plan = tls_plan("sha256:strict");
        tls_plan.mtls_enabled = true;

        for (family, address) in [
            (IpFamily::IPv4, "0.0.0.0:9000"),
            (IpFamily::IPv6, "[::]:9000"),
        ] {
            tenant.spec.network = Some(NetworkConfig {
                ip_families: vec![family],
                ..Default::default()
            });
            let statefulset = tenant
                .new_statefulset_with_tls_plan_and_cluster_domain(
                    &tenant.spec.pools[0],
                    &tls_plan,
                    "cluster.corp",
                )
                .unwrap();
            let pod = statefulset.spec.unwrap().template.spec.unwrap();
            let container = &pod.containers[0];
            let command = container
                .readiness_probe
                .as_ref()
                .and_then(|probe| probe.exec.as_ref())
                .and_then(|exec| exec.command.as_ref())
                .unwrap();
            assert_eq!(
                command,
                &[
                    "rustfs",
                    "health",
                    "--ready",
                    "--server-name",
                    "test-tenant-hl.default.svc.cluster.corp",
                    "--timeout",
                    "2",
                ]
            );
            let listen_address = container
                .env
                .as_ref()
                .unwrap()
                .iter()
                .find(|env| env.name == "RUSTFS_ADDRESS")
                .and_then(|env| env.value.as_deref());
            assert_eq!(listen_address, Some(address));
        }
    }

    #[test]
    fn mtls_curl_readiness_uses_ipv6_loopback_and_system_trust_for_custom_domain() {
        use crate::types::v1alpha1::network::{IpFamily, NetworkConfig};

        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.network = Some(NetworkConfig {
            ip_families: vec![IpFamily::IPv6],
            ..Default::default()
        });
        let tls_plan = TlsPlan::rollout(
            "/tls".to_string(),
            "sha256:mtls-system-ca".to_string(),
            "server-tls".to_string(),
            None,
            None,
            Some(SecretKeyReference {
                name: "client-ca".to_string(),
                key: "ca.crt".to_string(),
            }),
            false,
            true,
            false,
            None,
        );
        let statefulset = tenant
            .new_statefulset_with_tls_plan_and_cluster_domain(
                &tenant.spec.pools[0],
                &tls_plan,
                "cluster.corp",
            )
            .unwrap();
        let pod = statefulset.spec.unwrap().template.spec.unwrap();
        let command = pod.containers[0]
            .readiness_probe
            .as_ref()
            .and_then(|probe| probe.exec.as_ref())
            .and_then(|exec| exec.command.as_ref())
            .unwrap();

        assert!(command.windows(2).any(|w| w
            == [
                "--resolve",
                "test-tenant-hl.default.svc.cluster.corp:9000:[::1]"
            ]));
        assert_eq!(
            command.last().map(String::as_str),
            Some("https://test-tenant-hl.default.svc.cluster.corp:9000/health/ready")
        );
        assert!(!command.iter().any(|arg| arg == "--cacert"));
        assert!(
            command
                .windows(2)
                .any(|w| w == ["--cert", "/tls/client_cert.pem"])
        );
    }

    #[test]
    fn mtls_plan_uses_https_peer_urls_even_when_enable_internode_https_is_false() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.pools[0].servers = 4;
        let pool = &tenant.spec.pools[0];
        let plan = TlsPlan::rollout_certificates(
            "/var/run/rustfs/tls".to_string(),
            "sha256:mtls-peers".to_string(),
            vec![crate::types::v1alpha1::tls::TlsServerCertificateMount {
                secret_name: "server-tls".to_string(),
                domains: vec![None],
                ca_key: Some("ca.crt".to_string()),
            }],
            None,
            Some(SecretKeyReference {
                name: "client-ca".to_string(),
                key: "ca.crt".to_string(),
            }),
            false,
            false,
            false,
            None,
        );

        let sts = tenant
            .new_statefulset_with_tls_plan(pool, &plan)
            .expect("Should create StatefulSet with mTLS");
        let container = &sts
            .spec
            .as_ref()
            .expect("StatefulSet should have spec")
            .template
            .spec
            .as_ref()
            .expect("Pod template should have spec")
            .containers[0];
        let volumes = env_value(container, "RUSTFS_VOLUMES").expect("RUSTFS_VOLUMES should exist");
        assert!(
            volumes.starts_with("https://"),
            "expected https:// peer URLs for distributed mTLS tenant, got {volumes}"
        );
    }

    #[test]
    fn api_defaulted_probes_do_not_trigger_statefulset_update() {
        let tenant = crate::tests::create_test_tenant(None, None);
        let pool = &tenant.spec.pools[0];
        let mut statefulset = tenant
            .new_statefulset(pool)
            .expect("Should create StatefulSet with TLS disabled");

        let container = &mut statefulset
            .spec
            .as_mut()
            .expect("StatefulSet should have spec")
            .template
            .spec
            .as_mut()
            .expect("Pod template should have spec")
            .containers[0];
        for probe in [
            container.liveness_probe.as_mut(),
            container.readiness_probe.as_mut(),
            container.startup_probe.as_mut(),
        ]
        .into_iter()
        .flatten()
        {
            probe.timeout_seconds.get_or_insert(1);
            probe.period_seconds.get_or_insert(10);
            probe.success_threshold.get_or_insert(1);
            probe.failure_threshold.get_or_insert(3);
            probe.initial_delay_seconds.get_or_insert(0);
        }
        assert_eq!(
            container.readiness_probe.as_ref().unwrap().timeout_seconds,
            Some(5)
        );
        assert_eq!(
            container.liveness_probe.as_ref().unwrap().timeout_seconds,
            Some(1)
        );
        assert_eq!(
            container.startup_probe.as_ref().unwrap().timeout_seconds,
            Some(1)
        );

        let needs_update = tenant
            .statefulset_needs_update(&statefulset, pool)
            .expect("Should compare StatefulSet");
        assert!(
            !needs_update,
            "API-server defaulted probes should not trigger a StatefulSet update"
        );
    }

    // Test: Pod runs as non-root with proper security context
    #[test]
    fn test_statefulset_sets_security_context() {
        let tenant = crate::tests::create_test_tenant(None, None);
        let pool = &tenant.spec.pools[0];

        let statefulset = tenant
            .new_statefulset(pool)
            .expect("Should create StatefulSet");

        let pod_spec = statefulset
            .spec
            .expect("StatefulSet should have spec")
            .template
            .spec
            .expect("Pod template should have spec");
        assert_eq!(
            pod_spec.containers[0].image.as_deref(),
            Some("rustfs/rustfs:1.0.0")
        );

        let security_context = pod_spec
            .security_context
            .as_ref()
            .expect("Pod should have securityContext");

        assert_eq!(
            security_context.run_as_user,
            Some(DEFAULT_RUN_AS_USER),
            "Pod should run as RustFS user"
        );
        assert_eq!(
            security_context.run_as_group,
            Some(DEFAULT_RUN_AS_GROUP),
            "Pod should use RustFS primary group"
        );
        assert_eq!(
            security_context.fs_group,
            Some(DEFAULT_FS_GROUP),
            "Mounted volumes should be owned by RustFS group"
        );
        assert_eq!(
            security_context.fs_group_change_policy,
            Some("OnRootMismatch".to_string()),
            "fsGroup change policy should be set for PVC mounts"
        );
        assert_eq!(security_context.run_as_non_root, Some(true));
        assert_eq!(
            security_context
                .seccomp_profile
                .as_ref()
                .map(|profile| profile.type_.as_str()),
            Some("RuntimeDefault")
        );

        let container_security_context = pod_spec.containers[0]
            .security_context
            .as_ref()
            .expect("RustFS container should have securityContext");
        assert_eq!(
            container_security_context.allow_privilege_escalation,
            Some(false)
        );
        assert_eq!(
            container_security_context
                .capabilities
                .as_ref()
                .and_then(|capabilities| capabilities.drop.as_ref()),
            Some(&vec!["ALL".to_string()])
        );
        assert_eq!(
            container_security_context.read_only_root_filesystem, None,
            "readOnlyRootFilesystem is configurable but not required by restricted"
        );
        assert_eq!(
            pod_spec.host_users, None,
            "default tenants keep the Kubernetes host user namespace"
        );
    }

    #[test]
    fn empty_tenant_security_contexts_delegate_defaults_to_the_platform() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.security_context = Some(PodSecurityContextOverride::default());
        tenant.spec.container_security_context = Some(corev1::SecurityContext::default());

        let statefulset = tenant
            .new_statefulset(&tenant.spec.pools[0])
            .expect("empty contexts should render for platform admission");
        let pod_spec = statefulset
            .spec
            .expect("StatefulSet should have spec")
            .template
            .spec
            .expect("Pod template should have spec");
        let pod_context = pod_spec
            .security_context
            .expect("Pod should have a delegated securityContext");

        assert_eq!(pod_context.run_as_user, None);
        assert_eq!(pod_context.run_as_group, None);
        assert_eq!(pod_context.fs_group, None);
        assert_eq!(pod_context.run_as_non_root, None);
        assert_eq!(pod_context.seccomp_profile, None);
        assert_eq!(
            pod_context.fs_group_change_policy.as_deref(),
            Some("OnRootMismatch")
        );
        assert_eq!(pod_spec.host_users, Some(false));
        assert_eq!(
            pod_spec.containers[0].security_context,
            Some(corev1::SecurityContext::default())
        );
    }

    #[test]
    fn explicit_host_users_overrides_platform_delegation_default() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.security_context = Some(PodSecurityContextOverride::default());
        tenant.spec.container_security_context = Some(corev1::SecurityContext::default());
        tenant.spec.host_users = Some(true);

        let pod_spec = tenant
            .new_statefulset(&tenant.spec.pools[0])
            .expect("hostUsers override should render")
            .spec
            .expect("StatefulSet should have spec")
            .template
            .spec
            .expect("Pod template should have spec");
        assert_eq!(pod_spec.host_users, Some(true));
    }

    #[test]
    fn ipv6_network_config_listens_on_unspecified_v6() {
        use crate::types::v1alpha1::network::{IpFamily, IpFamilyPolicy, NetworkConfig};

        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.network = Some(NetworkConfig {
            ip_family_policy: Some(IpFamilyPolicy::SingleStack),
            ip_families: vec![IpFamily::IPv6],
        });

        let env = tenant
            .new_statefulset(&tenant.spec.pools[0])
            .expect("IPv6 Tenant should render")
            .spec
            .expect("StatefulSet should have spec")
            .template
            .spec
            .expect("Pod template should have spec")
            .containers[0]
            .env
            .clone()
            .unwrap_or_default();
        let value = |name: &str| {
            env.iter()
                .find(|var| var.name == name)
                .and_then(|var| var.value.clone())
        };
        assert_eq!(value("RUSTFS_ADDRESS").as_deref(), Some("[::]:9000"));
        assert_eq!(
            value("RUSTFS_CONSOLE_ADDRESS").as_deref(),
            Some("[::]:9001")
        );
    }

    #[test]
    fn host_users_change_marks_statefulset_for_update() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        let existing = tenant
            .new_statefulset(&tenant.spec.pools[0])
            .expect("existing StatefulSet");
        tenant.spec.host_users = Some(false);
        assert!(
            tenant
                .statefulset_needs_update(&existing, &tenant.spec.pools[0])
                .expect("compare should succeed")
        );
    }

    #[test]
    fn lone_empty_tenant_pod_context_retains_operator_defaults() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.security_context = Some(PodSecurityContextOverride::default());

        let statefulset = tenant
            .new_statefulset(&tenant.spec.pools[0])
            .expect("legacy empty Pod context should retain defaults");
        let pod_spec = statefulset
            .spec
            .expect("StatefulSet should have spec")
            .template
            .spec
            .expect("Pod template should have spec");
        let pod_context = pod_spec
            .security_context
            .expect("Pod should have a securityContext");

        assert_eq!(pod_context.run_as_user, Some(DEFAULT_RUN_AS_USER));
        assert_eq!(pod_context.run_as_group, Some(DEFAULT_RUN_AS_GROUP));
        assert_eq!(pod_context.fs_group, Some(DEFAULT_FS_GROUP));
        assert_eq!(pod_context.run_as_non_root, Some(true));
        assert_eq!(
            pod_context
                .seccomp_profile
                .as_ref()
                .map(|profile| profile.type_.as_str()),
            Some("RuntimeDefault")
        );
    }

    #[test]
    fn lone_empty_pool_container_context_retains_operator_defaults() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.pools[0].container_security_context = Some(corev1::SecurityContext::default());

        let statefulset = tenant
            .new_statefulset(&tenant.spec.pools[0])
            .expect("legacy empty container context should retain defaults");
        let container_context = statefulset
            .spec
            .expect("StatefulSet should have spec")
            .template
            .spec
            .expect("Pod template should have spec")
            .containers[0]
            .security_context
            .clone()
            .expect("RustFS container should have a securityContext");

        assert_eq!(container_context.allow_privilege_escalation, Some(false));
        assert_eq!(
            container_context.capabilities.and_then(|caps| caps.drop),
            Some(vec!["ALL".to_string()])
        );
    }

    #[test]
    fn empty_pool_security_contexts_block_tenant_and_operator_defaults() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.security_context = Some(PodSecurityContextOverride {
            run_as_user: Some(20_001),
            run_as_group: Some(20_002),
            fs_group: Some(20_003),
            run_as_non_root: Some(true),
            seccomp_profile: Some(runtime_default_seccomp_profile()),
        });
        tenant.spec.container_security_context = Some(corev1::SecurityContext {
            read_only_root_filesystem: Some(true),
            ..Default::default()
        });
        tenant.spec.pools[0].security_context = Some(PodSecurityContextOverride::default());
        tenant.spec.pools[0].container_security_context = Some(corev1::SecurityContext::default());

        let statefulset = tenant
            .new_statefulset(&tenant.spec.pools[0])
            .expect("pool delegation should override tenant defaults");
        let pod_spec = statefulset
            .spec
            .expect("StatefulSet should have spec")
            .template
            .spec
            .expect("Pod template should have spec");
        let pod_context = pod_spec
            .security_context
            .expect("Pod should have a delegated securityContext");

        assert_eq!(pod_context.run_as_user, None);
        assert_eq!(pod_context.run_as_group, None);
        assert_eq!(pod_context.fs_group, None);
        assert_eq!(pod_context.run_as_non_root, None);
        assert_eq!(pod_context.seccomp_profile, None);
        assert_eq!(
            pod_spec.containers[0].security_context,
            Some(corev1::SecurityContext::default())
        );
    }

    #[test]
    fn partial_pool_override_after_tenant_barrier_only_sets_declared_fields() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.security_context = Some(PodSecurityContextOverride::default());
        tenant.spec.container_security_context = Some(corev1::SecurityContext::default());
        tenant.spec.pools[0].security_context = Some(PodSecurityContextOverride {
            run_as_user: Some(20_001),
            ..Default::default()
        });
        tenant.spec.pools[0].container_security_context = Some(corev1::SecurityContext {
            run_as_user: Some(0),
            ..Default::default()
        });

        let statefulset = tenant
            .new_statefulset(&tenant.spec.pools[0])
            .expect("partial pool overrides should merge onto the delegated baseline");
        let pod_spec = statefulset
            .spec
            .expect("StatefulSet should have spec")
            .template
            .spec
            .expect("Pod template should have spec");
        let pod_context = pod_spec
            .security_context
            .expect("Pod should have a securityContext");
        let container_context = pod_spec.containers[0]
            .security_context
            .as_ref()
            .expect("Container should have a securityContext");

        assert_eq!(pod_context.run_as_user, Some(20_001));
        assert_eq!(pod_context.run_as_non_root, Some(true));
        assert_eq!(pod_context.run_as_group, None);
        assert_eq!(pod_context.fs_group, None);
        assert_eq!(pod_context.seccomp_profile, None);
        assert_eq!(container_context.run_as_user, Some(0));
        assert_eq!(container_context.run_as_non_root, Some(false));
        assert_eq!(container_context.allow_privilege_escalation, None);
        assert_eq!(container_context.capabilities, None);
    }

    #[test]
    fn known_tokio_io_uring_images_are_blocked_with_runtime_default_seccomp() {
        for image in [
            "rustfs/rustfs:1.0.0-alpha.99",
            "rustfs/rustfs:1.0.0-beta.8",
            "docker.io/rustfs/rustfs:1.0.0-beta.8-glibc",
            "ghcr.io/rustfs/rustfs:1.0.0-beta.8-glibc",
            "quay.io/rustfs/rustfs:1.0.0-beta.8-glibc",
            "registry-1.docker.io/rustfs/rustfs:v1.0.0-beta.7-glibc",
        ] {
            let mut tenant = crate::tests::create_test_tenant(None, None);
            tenant.spec.image = Some(image.to_string());

            let error = match tenant.validate_workload_security_compatibility() {
                Ok(()) => panic!("image {image} should be blocked"),
                Err(error) => error,
            };

            assert!(matches!(
                error,
                crate::types::error::Error::WorkloadSecurityIncompatible { message, .. }
                    if message.contains("rustfs/rustfs#4364")
                        && message.contains("pool-0")
                        && message.contains(image)
            ));
        }

        let image = "rustfs/rustfs:1.0.0-beta.8";
        let mut acknowledged_incompatible = crate::tests::create_test_tenant(None, None);
        acknowledged_incompatible.spec.image = Some(image.to_string());
        acknowledge_runtime_default_image(&mut acknowledged_incompatible, image);
        let error = acknowledged_incompatible
            .validate_workload_security_compatibility()
            .expect_err("an image acknowledgement must not override a known incompatibility");
        assert!(matches!(
            error,
            crate::types::error::Error::WorkloadSecurityIncompatible { message, .. }
                if message.contains("rustfs/rustfs#4364")
        ));
    }

    #[test]
    fn delegated_seccomp_still_blocks_known_incompatible_images() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.image = Some("rustfs/rustfs:1.0.0-beta.8".to_string());
        tenant.spec.security_context = Some(PodSecurityContextOverride::default());
        tenant.spec.container_security_context = Some(corev1::SecurityContext::default());

        let error = tenant
            .validate_workload_security_compatibility()
            .expect_err("an SCC may inject RuntimeDefault after admission");

        assert!(matches!(
            error,
            crate::types::error::Error::WorkloadSecurityIncompatible { message, .. }
                if message.contains("rustfs/rustfs#4364")
                    && message.contains("pool-0")
        ));
    }

    #[test]
    fn pool_barrier_restores_delegated_seccomp_image_gate() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.image = Some("rustfs/rustfs:1.0.0-beta.8".to_string());
        tenant.spec.security_context = Some(PodSecurityContextOverride {
            seccomp_profile: Some(corev1::SeccompProfile {
                type_: "Unconfined".to_string(),
                ..Default::default()
            }),
            ..Default::default()
        });
        tenant.spec.pools[0].security_context = Some(PodSecurityContextOverride::default());
        tenant.spec.pools[0].container_security_context = Some(corev1::SecurityContext::default());

        let error = tenant
            .validate_workload_security_compatibility()
            .expect_err("pool delegation should block the inherited Unconfined profile");

        assert!(matches!(
            error,
            crate::types::error::Error::WorkloadSecurityIncompatible { message, .. }
                if message.contains("rustfs/rustfs#4364")
                    && message.contains("pool-0")
        ));
    }

    #[test]
    fn explicit_pool_seccomp_after_tenant_barrier_overrides_delegated_gate() {
        for profile in [
            corev1::SeccompProfile {
                type_: "Unconfined".to_string(),
                ..Default::default()
            },
            corev1::SeccompProfile {
                type_: "Localhost".to_string(),
                localhost_profile: Some("profiles/rustfs-io-uring.json".to_string()),
            },
        ] {
            let mut tenant = crate::tests::create_test_tenant(None, None);
            tenant.spec.image = Some("rustfs/rustfs:1.0.0-beta.8".to_string());
            tenant.spec.security_context = Some(PodSecurityContextOverride::default());
            tenant.spec.container_security_context = Some(corev1::SecurityContext::default());
            tenant.spec.pools[0].security_context = Some(PodSecurityContextOverride {
                seccomp_profile: Some(profile),
                ..Default::default()
            });

            tenant
                .validate_workload_security_compatibility()
                .expect("an explicit compatible pool profile should override SCC injection risk");
        }
    }

    #[test]
    fn compatible_localhost_profile_allows_legacy_rustfs_image() {
        for image in [
            "docker.io/rustfs/rustfs:1.0.0-alpha.99",
            "docker.io/rustfs/rustfs:1.0.0-beta.8",
        ] {
            let mut tenant = crate::tests::create_test_tenant(None, None);
            tenant.spec.image = Some(image.to_string());
            tenant.spec.security_context = Some(PodSecurityContextOverride {
                seccomp_profile: Some(corev1::SeccompProfile {
                    localhost_profile: Some("profiles/rustfs-io-uring.json".to_string()),
                    type_: "Localhost".to_string(),
                }),
                ..Default::default()
            });

            tenant
                .validate_workload_security_compatibility()
                .unwrap_or_else(|error| {
                    panic!("image {image} should allow an explicit Localhost profile: {error}")
                });
        }
    }

    #[test]
    fn verified_compatible_rustfs_release_tags_are_accepted() {
        for image in [
            "rustfs/rustfs:1.0.0-beta.9",
            "docker.io/rustfs/rustfs:1.0.0-beta.9-glibc",
            "ghcr.io/rustfs/rustfs:1.0.0-beta.9-glibc",
            "quay.io/rustfs/rustfs:1.0.0-beta.9-glibc",
            "index.docker.io/rustfs/rustfs:v1.0.0-beta.10-glibc",
            "rustfs/rustfs:1.0.0",
            "rustfs/rustfs:1.0.1-glibc",
        ] {
            let mut tenant = crate::tests::create_test_tenant(None, None);
            tenant.spec.image = Some(image.to_string());

            tenant
                .validate_workload_security_compatibility()
                .unwrap_or_else(|error| panic!("image {image} should not be blocked: {error}"));
        }
    }

    #[test]
    fn unverifiable_images_are_blocked_with_implicit_runtime_default_seccomp() {
        for image in [
            "rustfs/rustfs:latest",
            "rustfs/rustfs",
            "rustfs/rustfs@sha256:0123456789abcdef",
            "rustfs/rustfs:1.0.0-beta.10@sha256:0123456789abcdef",
            "rustfs/rustfs:1.0.0-beta.10-preview.5",
            "rustfs/rustfs:nightly",
            "rustfs/rustfs:01.0.0",
            "rustfs/rustfs:1.00.0",
            "rustfs/rustfs:1.0.00",
            "rustfs/rustfs:1.0.0-beta.09",
            "rustfs/rustfs:1.0.0-beta.09-glibc",
            "registry.example.com/rustfs/rustfs:1.0.0-beta.10",
        ] {
            let mut tenant = crate::tests::create_test_tenant(None, None);
            tenant.spec.image = Some(image.to_string());

            let error = tenant
                .validate_workload_security_compatibility()
                .expect_err("unverifiable image should be blocked with implicit RuntimeDefault");
            assert!(matches!(
                error,
                crate::types::error::Error::WorkloadSecurityIncompatible { message, .. }
                    if message.contains(image)
                        && message.contains("cannot be verified")
                        && message.contains(RUNTIME_DEFAULT_IMAGE_ACK_ANNOTATION)
                        && message.contains("pool-0")
            ));
        }
    }

    #[test]
    fn runtime_default_image_ack_must_exactly_match_the_resolved_image() {
        let image = "rustfs/rustfs:latest";
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.image = Some(image.to_string());
        tenant.spec.security_context = Some(PodSecurityContextOverride {
            seccomp_profile: Some(runtime_default_seccomp_profile()),
            ..Default::default()
        });

        tenant
            .validate_workload_security_compatibility()
            .expect_err("an explicit RuntimeDefault profile must not acknowledge the image");

        acknowledge_runtime_default_image(&mut tenant, "rustfs/rustfs:nightly");
        tenant
            .validate_workload_security_compatibility()
            .expect_err("a mismatched image acknowledgement must not be accepted");

        acknowledge_runtime_default_image(&mut tenant, image);
        tenant
            .validate_workload_security_compatibility()
            .expect("a matching acknowledgement should permit an unverifiable mutable image");

        tenant.spec.image = Some("rustfs/rustfs:nightly".to_string());
        tenant
            .validate_workload_security_compatibility()
            .expect_err("changing the image must invalidate its previous acknowledgement");
    }

    #[test]
    fn digest_is_authoritative_over_a_legacy_looking_tag() {
        // Kubernetes pulls tag@digest references by digest, so the tag cannot prove which build
        // runs. A matching acknowledgement may therefore permit even a beta.8-looking digest.
        let image = "rustfs/rustfs:1.0.0-beta.8@sha256:0123456789abcdef";
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.image = Some(image.to_string());
        acknowledge_runtime_default_image(&mut tenant, image);

        tenant
            .validate_workload_security_compatibility()
            .expect("a matching acknowledgement should permit a digest-qualified image");
    }

    #[test]
    fn invalid_declared_security_profiles_are_rejected_before_image_compatibility() {
        let legacy_image = "rustfs/rustfs:1.0.0-beta.8".to_string();
        let mut cases = Vec::new();

        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.image = Some(legacy_image.clone());
        tenant.spec.security_context = Some(PodSecurityContextOverride {
            seccomp_profile: Some(corev1::SeccompProfile {
                type_: "Localhost".to_string(),
                ..Default::default()
            }),
            ..Default::default()
        });
        cases.push((
            tenant,
            "spec.securityContext.seccompProfile.localhostProfile",
            "must be nonblank",
        ));

        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.image = Some(legacy_image.clone());
        tenant.spec.container_security_context = Some(corev1::SecurityContext {
            seccomp_profile: Some(corev1::SeccompProfile {
                localhost_profile: Some("profiles/invalid.json".to_string()),
                type_: "RuntimeDefault".to_string(),
            }),
            ..Default::default()
        });
        cases.push((
            tenant,
            "spec.containerSecurityContext.seccompProfile.localhostProfile",
            "must be omitted",
        ));

        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.image = Some(legacy_image.clone());
        tenant.spec.container_security_context = Some(corev1::SecurityContext {
            app_armor_profile: Some(corev1::AppArmorProfile {
                type_: "Invalid".to_string(),
                ..Default::default()
            }),
            ..Default::default()
        });
        cases.push((
            tenant,
            "spec.containerSecurityContext.appArmorProfile.type",
            "must be RuntimeDefault, Localhost, or Unconfined",
        ));

        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.image = Some(legacy_image.clone());
        tenant.spec.pools[0].security_context = Some(PodSecurityContextOverride {
            seccomp_profile: Some(corev1::SeccompProfile {
                localhost_profile: Some("   ".to_string()),
                type_: "Localhost".to_string(),
            }),
            ..Default::default()
        });
        cases.push((
            tenant,
            "spec.pools[name=pool-0].securityContext.seccompProfile.localhostProfile",
            "must be nonblank",
        ));

        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.image = Some(legacy_image.clone());
        tenant.spec.pools[0].container_security_context = Some(corev1::SecurityContext {
            seccomp_profile: Some(corev1::SeccompProfile {
                type_: "Unknown".to_string(),
                ..Default::default()
            }),
            ..Default::default()
        });
        cases.push((
            tenant,
            "spec.pools[name=pool-0].containerSecurityContext.seccompProfile.type",
            "must be RuntimeDefault, Localhost, or Unconfined",
        ));

        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.image = Some(legacy_image.clone());
        tenant.spec.security_context = Some(PodSecurityContextOverride {
            seccomp_profile: Some(corev1::SeccompProfile {
                localhost_profile: Some("/profiles/rustfs.json".to_string()),
                type_: "Localhost".to_string(),
            }),
            ..Default::default()
        });
        cases.push((
            tenant,
            "spec.securityContext.seccompProfile.localhostProfile",
            "must be a relative path",
        ));

        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.image = Some(legacy_image.clone());
        tenant.spec.pools[0].container_security_context = Some(corev1::SecurityContext {
            seccomp_profile: Some(corev1::SeccompProfile {
                localhost_profile: Some("profiles/../rustfs.json".to_string()),
                type_: "Localhost".to_string(),
            }),
            ..Default::default()
        });
        cases.push((
            tenant,
            "spec.pools[name=pool-0].containerSecurityContext.seccompProfile.localhostProfile",
            "must not contain '..'",
        ));

        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.image = Some(legacy_image.clone());
        tenant.spec.container_security_context = Some(corev1::SecurityContext {
            app_armor_profile: Some(corev1::AppArmorProfile {
                localhost_profile: Some(" profiles/rustfs".to_string()),
                type_: "Localhost".to_string(),
            }),
            ..Default::default()
        });
        cases.push((
            tenant,
            "spec.containerSecurityContext.appArmorProfile.localhostProfile",
            "must not be padded with whitespace",
        ));

        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.image = Some(legacy_image.clone());
        tenant.spec.pools[0].container_security_context = Some(corev1::SecurityContext {
            app_armor_profile: Some(corev1::AppArmorProfile {
                localhost_profile: Some("a".repeat(MAX_APP_ARMOR_LOCALHOST_PROFILE_LENGTH + 1)),
                type_: "Localhost".to_string(),
            }),
            ..Default::default()
        });
        cases.push((
            tenant,
            "spec.pools[name=pool-0].containerSecurityContext.appArmorProfile.localhostProfile",
            "must be at most 4095 bytes",
        ));

        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.image = Some(legacy_image);
        tenant.spec.pools[0].container_security_context = Some(corev1::SecurityContext {
            app_armor_profile: Some(corev1::AppArmorProfile {
                localhost_profile: Some("profiles/invalid".to_string()),
                type_: "Unconfined".to_string(),
            }),
            ..Default::default()
        });
        cases.push((
            tenant,
            "spec.pools[name=pool-0].containerSecurityContext.appArmorProfile.localhostProfile",
            "must be omitted",
        ));

        for (tenant, field, detail) in cases {
            let message = invalid_security_profile_error_message(&tenant);
            assert!(message.contains(field), "missing field path in: {message}");
            assert!(
                message.contains(detail),
                "missing validation detail in: {message}"
            );
            assert!(
                !message.contains("io_uring"),
                "profile validation must run before image compatibility: {message}"
            );
        }
    }

    #[test]
    fn valid_declared_security_profiles_are_accepted_at_every_scope() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.image = Some("rustfs/rustfs:1.0.0-beta.8-glibc".to_string());
        tenant.spec.security_context = Some(PodSecurityContextOverride {
            seccomp_profile: Some(corev1::SeccompProfile {
                type_: "RuntimeDefault".to_string(),
                ..Default::default()
            }),
            ..Default::default()
        });
        tenant.spec.container_security_context = Some(corev1::SecurityContext {
            app_armor_profile: Some(corev1::AppArmorProfile {
                type_: "RuntimeDefault".to_string(),
                ..Default::default()
            }),
            seccomp_profile: Some(corev1::SeccompProfile {
                type_: "Unconfined".to_string(),
                ..Default::default()
            }),
            ..Default::default()
        });
        tenant.spec.pools[0].security_context = Some(PodSecurityContextOverride {
            seccomp_profile: Some(corev1::SeccompProfile {
                type_: "Unconfined".to_string(),
                ..Default::default()
            }),
            ..Default::default()
        });
        tenant.spec.pools[0].container_security_context = Some(corev1::SecurityContext {
            app_armor_profile: Some(corev1::AppArmorProfile {
                localhost_profile: Some("profiles/rustfs-apparmor".to_string()),
                type_: "Localhost".to_string(),
            }),
            seccomp_profile: Some(corev1::SeccompProfile {
                localhost_profile: Some("profiles/rustfs-seccomp.json".to_string()),
                type_: "Localhost".to_string(),
            }),
            ..Default::default()
        });

        tenant
            .validate_workload_security_compatibility()
            .expect("valid Localhost container override should allow the legacy image");
    }

    #[test]
    fn security_context_overrides_merge_from_tenant_and_pool() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.security_context = Some(PodSecurityContextOverride {
            run_as_user: Some(20_001),
            run_as_non_root: Some(false),
            seccomp_profile: Some(corev1::SeccompProfile {
                localhost_profile: Some("profiles/rustfs.json".to_string()),
                type_: "Localhost".to_string(),
            }),
            ..Default::default()
        });
        tenant.spec.container_security_context = Some(corev1::SecurityContext {
            capabilities: Some(corev1::Capabilities {
                add: Some(vec!["NET_BIND_SERVICE".to_string()]),
                ..Default::default()
            }),
            read_only_root_filesystem: Some(true),
            ..Default::default()
        });
        tenant.spec.pools[0].security_context = Some(PodSecurityContextOverride {
            run_as_group: Some(30_001),
            ..Default::default()
        });
        tenant.spec.pools[0].container_security_context = Some(corev1::SecurityContext {
            allow_privilege_escalation: Some(true),
            capabilities: Some(corev1::Capabilities {
                drop: Some(vec![]),
                ..Default::default()
            }),
            ..Default::default()
        });

        let statefulset = tenant
            .new_statefulset(&tenant.spec.pools[0])
            .expect("Should create StatefulSet");
        let pod_spec = statefulset
            .spec
            .expect("StatefulSet should have spec")
            .template
            .spec
            .expect("Pod template should have spec");
        let pod_context = pod_spec
            .security_context
            .expect("Pod should have securityContext");

        assert_eq!(pod_context.run_as_user, Some(20_001));
        assert_eq!(pod_context.run_as_group, Some(30_001));
        assert_eq!(pod_context.fs_group, Some(DEFAULT_FS_GROUP));
        assert_eq!(pod_context.run_as_non_root, Some(false));
        assert_eq!(
            pod_context
                .seccomp_profile
                .as_ref()
                .map(|profile| profile.type_.as_str()),
            Some("Localhost")
        );

        let container_context = pod_spec.containers[0]
            .security_context
            .as_ref()
            .expect("RustFS container should have securityContext");
        assert_eq!(container_context.allow_privilege_escalation, Some(true));
        assert_eq!(container_context.read_only_root_filesystem, Some(true));
        assert_eq!(container_context.run_as_non_root, None);
        assert_eq!(container_context.seccomp_profile, None);
        assert_eq!(
            container_context
                .capabilities
                .as_ref()
                .and_then(|capabilities| capabilities.add.as_ref()),
            Some(&vec!["NET_BIND_SERVICE".to_string()])
        );
        assert_eq!(
            container_context
                .capabilities
                .as_ref()
                .and_then(|capabilities| capabilities.drop.as_ref()),
            Some(&vec![])
        );
    }

    #[test]
    fn partial_container_override_preserves_safe_defaults() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.container_security_context = Some(corev1::SecurityContext {
            read_only_root_filesystem: Some(true),
            ..Default::default()
        });

        let statefulset = tenant
            .new_statefulset(&tenant.spec.pools[0])
            .expect("Should create StatefulSet");
        let context = statefulset
            .spec
            .expect("StatefulSet should have spec")
            .template
            .spec
            .expect("Pod template should have spec")
            .containers[0]
            .security_context
            .clone()
            .expect("RustFS container should have securityContext");

        assert_eq!(context.allow_privilege_escalation, Some(false));
        assert_eq!(context.read_only_root_filesystem, Some(true));
        assert_eq!(
            context
                .capabilities
                .as_ref()
                .and_then(|capabilities| capabilities.drop.as_ref()),
            Some(&vec!["ALL".to_string()])
        );
    }

    #[test]
    fn legacy_root_override_disables_implicit_run_as_non_root() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.security_context = Some(PodSecurityContextOverride {
            run_as_user: Some(0),
            ..Default::default()
        });

        let statefulset = tenant
            .new_statefulset(&tenant.spec.pools[0])
            .expect("Should create StatefulSet");
        let context = statefulset
            .spec
            .expect("StatefulSet should have spec")
            .template
            .spec
            .expect("Pod template should have spec")
            .security_context
            .expect("Pod should have securityContext");

        assert_eq!(context.run_as_user, Some(0));
        assert_eq!(context.run_as_non_root, Some(false));
    }

    #[test]
    fn container_root_override_derives_non_root_false_at_tenant_and_pool_scopes() {
        for pool_scope in [false, true] {
            let mut tenant = crate::tests::create_test_tenant(None, None);
            let root_context = corev1::SecurityContext {
                run_as_user: Some(0),
                ..Default::default()
            };
            if pool_scope {
                tenant.spec.pools[0].container_security_context = Some(root_context);
            } else {
                tenant.spec.container_security_context = Some(root_context);
            }

            tenant
                .validate_workload_security_compatibility()
                .expect("implicit container runAsNonRoot should follow the container UID");
            let statefulset = tenant
                .new_statefulset(&tenant.spec.pools[0])
                .expect("root container override should render consistently");
            let pod_spec = statefulset
                .spec
                .expect("StatefulSet should have spec")
                .template
                .spec
                .expect("Pod template should have spec");
            let container_context = pod_spec.containers[0]
                .security_context
                .as_ref()
                .expect("RustFS container should have securityContext");

            assert_eq!(
                pod_spec.security_context.unwrap().run_as_non_root,
                Some(true)
            );
            assert_eq!(container_context.run_as_user, Some(0));
            assert_eq!(container_context.run_as_non_root, Some(false));
        }
    }

    #[test]
    fn explicit_root_and_non_root_true_is_rejected_before_rendering() {
        let mut cases = Vec::new();

        let mut tenant_container = crate::tests::create_test_tenant(None, None);
        tenant_container.spec.container_security_context = Some(corev1::SecurityContext {
            run_as_user: Some(0),
            run_as_non_root: Some(true),
            ..Default::default()
        });
        cases.push(tenant_container);

        let mut pool_container = crate::tests::create_test_tenant(None, None);
        pool_container.spec.pools[0].container_security_context = Some(corev1::SecurityContext {
            run_as_user: Some(0),
            run_as_non_root: Some(true),
            ..Default::default()
        });
        cases.push(pool_container);

        let mut inherited_pod_true = crate::tests::create_test_tenant(None, None);
        inherited_pod_true.spec.security_context = Some(PodSecurityContextOverride {
            run_as_non_root: Some(true),
            ..Default::default()
        });
        inherited_pod_true.spec.pools[0].container_security_context =
            Some(corev1::SecurityContext {
                run_as_user: Some(0),
                ..Default::default()
            });
        cases.push(inherited_pod_true);

        for tenant in cases {
            let error = tenant
                .validate_workload_security_compatibility()
                .expect_err("UID 0 with explicit runAsNonRoot=true should be rejected");
            assert!(matches!(
                error,
                crate::types::error::Error::InvalidWorkloadSecurityProfile { message, .. }
                    if message.contains("pool-0")
                        && message.contains("UID 0")
                        && message.contains("explicitly true")
            ));

            let render_error = tenant
                .new_statefulset(&tenant.spec.pools[0])
                .expect_err("contradictory identity must fail before StatefulSet rendering");
            assert!(matches!(
                render_error,
                crate::types::error::Error::InvalidWorkloadSecurityProfile { .. }
            ));
        }
    }

    #[test]
    fn container_non_root_uid_overrides_implicit_pod_root_identity() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.security_context = Some(PodSecurityContextOverride {
            run_as_user: Some(0),
            ..Default::default()
        });
        tenant.spec.container_security_context = Some(corev1::SecurityContext {
            run_as_user: Some(20_001),
            ..Default::default()
        });

        let statefulset = tenant
            .new_statefulset(&tenant.spec.pools[0])
            .expect("container non-root UID should override the Pod root identity");
        let pod_spec = statefulset
            .spec
            .expect("StatefulSet should have spec")
            .template
            .spec
            .expect("Pod template should have spec");
        let container_context = pod_spec.containers[0]
            .security_context
            .as_ref()
            .expect("RustFS container should have securityContext");

        assert_eq!(
            pod_spec.security_context.unwrap().run_as_non_root,
            Some(false)
        );
        assert_eq!(container_context.run_as_user, Some(20_001));
        assert_eq!(container_context.run_as_non_root, Some(true));
    }

    #[test]
    fn pool_replaces_tagged_container_security_profiles_atomically() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.container_security_context = Some(corev1::SecurityContext {
            app_armor_profile: Some(corev1::AppArmorProfile {
                localhost_profile: Some("profiles/tenant-apparmor".to_string()),
                type_: "Localhost".to_string(),
            }),
            seccomp_profile: Some(corev1::SeccompProfile {
                localhost_profile: Some("profiles/tenant-seccomp.json".to_string()),
                type_: "Localhost".to_string(),
            }),
            ..Default::default()
        });
        tenant.spec.pools[0].container_security_context = Some(corev1::SecurityContext {
            app_armor_profile: Some(corev1::AppArmorProfile {
                type_: "RuntimeDefault".to_string(),
                ..Default::default()
            }),
            seccomp_profile: Some(corev1::SeccompProfile {
                type_: "RuntimeDefault".to_string(),
                ..Default::default()
            }),
            ..Default::default()
        });

        let statefulset = tenant
            .new_statefulset(&tenant.spec.pools[0])
            .expect("Should create StatefulSet");
        let context = statefulset
            .spec
            .expect("StatefulSet should have spec")
            .template
            .spec
            .expect("Pod template should have spec")
            .containers[0]
            .security_context
            .clone()
            .expect("RustFS container should have securityContext");

        let app_armor = context
            .app_armor_profile
            .expect("AppArmor profile should be set");
        assert_eq!(app_armor.type_, "RuntimeDefault");
        assert_eq!(app_armor.localhost_profile, None);

        let seccomp = context
            .seccomp_profile
            .expect("Seccomp profile should be set");
        assert_eq!(seccomp.type_, "RuntimeDefault");
        assert_eq!(seccomp.localhost_profile, None);
    }

    // Test: Default logging mode is stdout (no volumes)
    #[test]
    fn test_default_logging_is_stdout() {
        let tenant = crate::tests::create_test_tenant(None, None);
        let pool = &tenant.spec.pools[0];

        let statefulset = tenant
            .new_statefulset(pool)
            .expect("Should create StatefulSet");

        let pod_spec = statefulset
            .spec
            .expect("StatefulSet should have spec")
            .template
            .spec
            .expect("Pod template should have spec");

        // Default: no log volumes (stdout logging)
        let volumes = pod_spec.volumes.unwrap_or_default();
        let has_log_volume = volumes.iter().any(|v| v.name == "logs");
        assert!(!has_log_volume, "Default should not have log volume");

        // Should not have log volume mounts
        let container = pod_spec.containers.first().expect("Should have container");
        let empty_mounts = vec![];
        let mounts = container.volume_mounts.as_ref().unwrap_or(&empty_mounts);
        let has_log_mount = mounts.iter().any(|m| m.name == "logs");
        assert!(!has_log_mount, "Default should not have log volume mount");
    }

    // Test: EmptyDir logging mode creates volume
    #[test]
    fn test_emptydir_logging_creates_volume() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.logging = Some(LoggingConfig {
            mode: LoggingMode::EmptyDir,
            storage_size: None,
            storage_class: None,
            mount_path: None,
        });
        let pool = &tenant.spec.pools[0];

        let statefulset = tenant
            .new_statefulset(pool)
            .expect("Should create StatefulSet");

        let pod_spec = statefulset
            .spec
            .expect("StatefulSet should have spec")
            .template
            .spec
            .expect("Pod template should have spec");

        // Should have emptyDir log volume
        let volumes = pod_spec
            .volumes
            .as_ref()
            .expect("Pod should define volumes");
        let log_volume = volumes
            .iter()
            .find(|v| v.name == "logs")
            .expect("Should have logs volume");
        assert!(
            log_volume.empty_dir.is_some(),
            "Logs volume should be emptyDir"
        );

        // Should have log volume mount
        let container = pod_spec.containers.first().expect("Should have container");
        let mounts = container
            .volume_mounts
            .as_ref()
            .expect("Container should have mounts");
        let log_mount = mounts
            .iter()
            .find(|m| m.name == "logs")
            .expect("Should have logs mount");
        assert_eq!(log_mount.mount_path, "/logs", "Logs should mount at /logs");
    }

    // Test: Persistent logging mode creates PVC
    #[test]
    fn test_persistent_logging_creates_pvc() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.logging = Some(LoggingConfig {
            mode: LoggingMode::Persistent,
            storage_size: Some("10Gi".to_string()),
            storage_class: Some("fast-ssd".to_string()),
            mount_path: None,
        });
        let pool = &tenant.spec.pools[0];

        let statefulset = tenant
            .new_statefulset(pool)
            .expect("Should create StatefulSet");

        // Should have log PVC in volumeClaimTemplates
        let vcts = statefulset
            .spec
            .as_ref()
            .and_then(|s| s.volume_claim_templates.as_ref())
            .expect("Should have volumeClaimTemplates");

        let log_pvc = vcts
            .iter()
            .find(|v| v.metadata.name.as_deref() == Some("logs"))
            .expect("Should have logs PVC");

        // Verify PVC spec
        let pvc_spec = log_pvc.spec.as_ref().expect("PVC should have spec");
        assert_eq!(
            pvc_spec.storage_class_name.as_deref(),
            Some("fast-ssd"),
            "Should use specified storage class"
        );

        let storage = pvc_spec
            .resources
            .as_ref()
            .and_then(|r| r.requests.as_ref())
            .and_then(|r| r.get("storage"))
            .map(|q| q.0.as_str())
            .expect("Should have storage request");
        assert_eq!(storage, "10Gi", "Should request 10Gi storage");
    }

    // Test: StatefulSet uses correct service account
    #[test]
    fn test_statefulset_uses_default_sa() {
        let tenant = crate::tests::create_test_tenant(None, None);
        let pool = &tenant.spec.pools[0];

        let statefulset = tenant
            .new_statefulset(pool)
            .expect("Should create StatefulSet");
        assert!(uses_unpartitioned_rolling_update(
            statefulset
                .spec
                .as_ref()
                .and_then(|spec| spec.update_strategy.as_ref())
        ));

        let pod_spec = statefulset
            .spec
            .expect("StatefulSet should have spec")
            .template
            .spec
            .expect("Pod template should have spec");

        assert_eq!(
            pod_spec.service_account_name,
            Some("test-tenant-sa".to_string()),
            "Pod should use default service account"
        );
        assert_eq!(pod_spec.automount_service_account_token, Some(false));
    }

    // Test: StatefulSet uses custom service account
    #[test]
    fn test_statefulset_uses_custom_sa() {
        let tenant = crate::tests::create_test_tenant(Some("my-custom-sa".to_string()), Some(true));
        let pool = &tenant.spec.pools[0];

        let statefulset = tenant
            .new_statefulset(pool)
            .expect("Should create StatefulSet");
        assert_eq!(
            statefulset
                .spec
                .as_ref()
                .and_then(|spec| spec.update_strategy.as_ref()),
            None
        );

        let pod_spec = statefulset
            .spec
            .expect("StatefulSet should have spec")
            .template
            .spec
            .expect("Pod template should have spec");

        assert_eq!(
            pod_spec.service_account_name,
            Some("my-custom-sa".to_string()),
            "Pod should use custom service account"
        );
        assert_eq!(pod_spec.automount_service_account_token, None);
    }

    #[test]
    fn default_service_account_token_hardening_triggers_statefulset_update() {
        let tenant = crate::tests::create_test_tenant(None, None);
        let pool = &tenant.spec.pools[0];
        let mut statefulset = tenant
            .new_statefulset(pool)
            .expect("Should create StatefulSet");
        statefulset
            .spec
            .as_mut()
            .expect("StatefulSet should have spec")
            .template
            .spec
            .as_mut()
            .expect("Pod template should have spec")
            .automount_service_account_token = None;

        assert!(
            tenant
                .statefulset_needs_update(&statefulset, pool)
                .expect("Should compare StatefulSet"),
            "Legacy default ServiceAccount token automount should trigger a rollout"
        );
    }

    #[test]
    fn default_service_account_token_hardening_replaces_non_rolling_strategy() {
        let tenant = crate::tests::create_test_tenant(None, None);
        let pool = &tenant.spec.pools[0];
        let mut statefulset = tenant
            .new_statefulset(pool)
            .expect("Should create StatefulSet");
        statefulset
            .spec
            .as_mut()
            .expect("StatefulSet should have spec")
            .update_strategy = Some(v1::StatefulSetUpdateStrategy {
            type_: Some("OnDelete".to_string()),
            ..Default::default()
        });

        assert!(
            tenant
                .statefulset_needs_update(&statefulset, pool)
                .expect("Should compare StatefulSet"),
            "OnDelete must not leave legacy Pods with mounted API tokens"
        );
    }

    #[test]
    fn default_service_account_token_hardening_removes_rolling_partition() {
        let tenant = crate::tests::create_test_tenant(None, None);
        let pool = &tenant.spec.pools[0];
        let mut statefulset = tenant
            .new_statefulset(pool)
            .expect("Should create StatefulSet");
        statefulset
            .spec
            .as_mut()
            .expect("StatefulSet should have spec")
            .update_strategy = Some(v1::StatefulSetUpdateStrategy {
            type_: Some("RollingUpdate".to_string()),
            rolling_update: Some(v1::RollingUpdateStatefulSetStrategy {
                partition: Some(1),
                ..Default::default()
            }),
        });

        assert!(
            tenant
                .statefulset_needs_update(&statefulset, pool)
                .expect("Should compare StatefulSet"),
            "a rolling partition must not leave legacy Pods with mounted API tokens"
        );
    }

    #[test]
    fn custom_service_account_token_projection_does_not_reconcile_loop() {
        let tenant = crate::tests::create_test_tenant(Some("my-custom-sa".to_string()), None);
        let pool = &tenant.spec.pools[0];
        let mut statefulset = tenant
            .new_statefulset(pool)
            .expect("Should create StatefulSet");
        statefulset
            .spec
            .as_mut()
            .expect("StatefulSet should have spec")
            .template
            .spec
            .as_mut()
            .expect("Pod template should have spec")
            .automount_service_account_token = Some(true);

        assert!(
            !tenant
                .statefulset_needs_update(&statefulset, pool)
                .expect("Should compare StatefulSet"),
            "Custom ServiceAccount token projection should remain user-managed"
        );
    }

    // Test: StatefulSet renders tenant-level image pull secret
    #[test]
    fn test_statefulset_renders_image_pull_secret() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.image_pull_secret = Some(image_pull_secret("registry-cred"));
        let pool = &tenant.spec.pools[0];

        let statefulset = tenant
            .new_statefulset(pool)
            .expect("Should create StatefulSet");

        let pod_spec = statefulset
            .spec
            .expect("StatefulSet should have spec")
            .template
            .spec
            .expect("Pod template should have spec");

        assert_eq!(
            pod_spec.image_pull_secrets,
            Some(vec![image_pull_secret("registry-cred")]),
            "Pod should use tenant image pull secret"
        );
    }

    // Test: StatefulSet applies pool-level node selector
    #[test]
    fn test_statefulset_applies_node_selector() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        let mut node_selector = std::collections::BTreeMap::new();
        node_selector.insert("storage-type".to_string(), "nvme".to_string());
        tenant.spec.pools[0].scheduling.node_selector = Some(node_selector.clone());

        let pool = &tenant.spec.pools[0];
        let statefulset = tenant
            .new_statefulset(pool)
            .expect("Should create StatefulSet");

        let pod_spec = statefulset
            .spec
            .expect("StatefulSet should have spec")
            .template
            .spec
            .expect("Pod template should have spec");

        assert_eq!(
            pod_spec.node_selector,
            Some(node_selector),
            "Pod should use pool-level node selector"
        );
    }

    // Test: StatefulSet applies pool-level tolerations
    #[test]
    fn test_statefulset_applies_tolerations() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        let tolerations = vec![corev1::Toleration {
            key: Some("spot-instance".to_string()),
            operator: Some("Equal".to_string()),
            value: Some("true".to_string()),
            effect: Some("NoSchedule".to_string()),
            ..Default::default()
        }];
        tenant.spec.pools[0].scheduling.tolerations = Some(tolerations.clone());

        let pool = &tenant.spec.pools[0];
        let statefulset = tenant
            .new_statefulset(pool)
            .expect("Should create StatefulSet");

        let pod_spec = statefulset
            .spec
            .expect("StatefulSet should have spec")
            .template
            .spec
            .expect("Pod template should have spec");

        assert_eq!(
            pod_spec.tolerations,
            Some(tolerations),
            "Pod should use pool-level tolerations"
        );
    }

    // Test: Pool-level priority class overrides tenant-level
    #[test]
    fn test_pool_priority_class_overrides_tenant() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.priority_class_name = Some("tenant-priority".to_string());
        tenant.spec.pools[0].scheduling.priority_class_name = Some("pool-priority".to_string());

        let pool = &tenant.spec.pools[0];
        let statefulset = tenant
            .new_statefulset(pool)
            .expect("Should create StatefulSet");

        let pod_spec = statefulset
            .spec
            .expect("StatefulSet should have spec")
            .template
            .spec
            .expect("Pod template should have spec");

        assert_eq!(
            pod_spec.priority_class_name,
            Some("pool-priority".to_string()),
            "Pool-level priority class should override tenant-level"
        );
    }

    // Test: Tenant-level priority class used when pool-level not set
    #[test]
    fn test_tenant_priority_class_fallback() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.priority_class_name = Some("tenant-priority".to_string());
        // pool.priority_class_name remains None

        let pool = &tenant.spec.pools[0];
        let statefulset = tenant
            .new_statefulset(pool)
            .expect("Should create StatefulSet");

        let pod_spec = statefulset
            .spec
            .expect("StatefulSet should have spec")
            .template
            .spec
            .expect("Pod template should have spec");

        assert_eq!(
            pod_spec.priority_class_name,
            Some("tenant-priority".to_string()),
            "Should fall back to tenant-level priority class when pool-level not set"
        );
    }

    // Test: Pool-level resources applied to container
    #[test]
    fn test_pool_resources_applied_to_container() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        let mut requests = std::collections::BTreeMap::new();
        requests.insert(
            "cpu".to_string(),
            k8s_openapi::apimachinery::pkg::api::resource::Quantity("4".to_string()),
        );
        requests.insert(
            "memory".to_string(),
            k8s_openapi::apimachinery::pkg::api::resource::Quantity("16Gi".to_string()),
        );

        tenant.spec.pools[0].scheduling.resources = Some(corev1::ResourceRequirements {
            requests: Some(requests.clone()),
            limits: None,
            claims: None,
        });

        let pool = &tenant.spec.pools[0];
        let statefulset = tenant
            .new_statefulset(pool)
            .expect("Should create StatefulSet");

        let container = &statefulset
            .spec
            .expect("StatefulSet should have spec")
            .template
            .spec
            .expect("Pod template should have spec")
            .containers[0];

        assert!(
            container.resources.is_some(),
            "Container should have resources"
        );
        assert_eq!(
            container.resources.as_ref().unwrap().requests,
            Some(requests),
            "Container should use pool-level resource requests"
        );
    }

    #[test]
    fn readiness_probe_configuration_preserves_tls_and_other_probes() {
        for tls in [TlsPlan::disabled(), tls_plan("sha256:readiness")] {
            let mut tenant = crate::tests::create_test_tenant(None, None);
            let baseline = tenant
                .new_statefulset_with_tls_plan(&tenant.spec.pools[0], &tls)
                .expect("default StatefulSet should render");
            let baseline_container = &baseline.spec.unwrap().template.spec.unwrap().containers[0];

            for (config, expected) in [
                (None, [0, 5, 10, 3, 1]),
                (Some(ReadinessProbeConfig::default()), [0, 5, 10, 3, 1]),
                (
                    Some(ReadinessProbeConfig {
                        timeout_seconds: Some(8),
                        ..Default::default()
                    }),
                    [0, 8, 10, 3, 1],
                ),
                (
                    Some(ReadinessProbeConfig {
                        initial_delay_seconds: Some(2),
                        timeout_seconds: Some(8),
                        period_seconds: Some(15),
                        failure_threshold: Some(4),
                        success_threshold: Some(2),
                    }),
                    [2, 8, 15, 4, 2],
                ),
            ] {
                tenant.spec.readiness_probe = config;
                let statefulset = tenant
                    .new_statefulset_with_tls_plan(&tenant.spec.pools[0], &tls)
                    .expect("configured StatefulSet should render");
                let container = &statefulset.spec.unwrap().template.spec.unwrap().containers[0];
                let probe = container.readiness_probe.as_ref().unwrap();
                let http_get = probe.http_get.as_ref().unwrap();
                assert_eq!(http_get.path.as_deref(), Some("/health/ready"));
                assert_eq!(
                    http_get.port,
                    k8s_openapi::apimachinery::pkg::util::intstr::IntOrString::Int(9000)
                );
                assert_eq!(http_get.scheme.as_deref(), Some(tls.probe_scheme));
                assert_eq!(
                    [
                        probe.initial_delay_seconds,
                        probe.timeout_seconds,
                        probe.period_seconds,
                        probe.failure_threshold,
                        probe.success_threshold,
                    ],
                    expected.map(Some)
                );
                assert_eq!(
                    probe.http_get,
                    baseline_container
                        .readiness_probe
                        .as_ref()
                        .unwrap()
                        .http_get
                );
                assert_eq!(container.liveness_probe, baseline_container.liveness_probe);
                assert_eq!(container.startup_probe, baseline_container.startup_probe);
            }
        }
    }

    #[test]
    fn readiness_timing_preserves_mtls_handlers_and_converges() {
        for mode in ["curl", "exec", "rustfs", "tcp", "tcpSocket"] {
            let mut tenant = crate::tests::create_test_tenant(None, None);
            tenant.spec.env.push(corev1::EnvVar {
                name: "TENANT_MTLS_READINESS_PROBE".to_string(),
                value: Some(mode.to_string()),
                ..Default::default()
            });
            let mut tls = tls_plan("sha256:readiness-mtls");
            tls.mtls_enabled = true;
            let pool = tenant.spec.pools[0].clone();
            let baseline = tenant.new_statefulset_with_tls_plan(&pool, &tls).unwrap();
            let baseline_container = &baseline
                .spec
                .as_ref()
                .unwrap()
                .template
                .spec
                .as_ref()
                .unwrap()
                .containers[0];
            let baseline_probe = baseline_container.readiness_probe.as_ref().unwrap();
            let is_tcp = mode.eq_ignore_ascii_case("tcp") || mode.eq_ignore_ascii_case("tcpsocket");
            assert_eq!(baseline_probe.exec.is_some(), !is_tcp);
            assert_eq!(baseline_probe.tcp_socket.is_some(), is_tcp);
            if !is_tcp {
                let first_arg = baseline_probe
                    .exec
                    .as_ref()
                    .and_then(|exec| exec.command.as_ref())
                    .and_then(|cmd| cmd.first())
                    .map(String::as_str);
                let expected_binary = if mode == "rustfs" { "rustfs" } else { "curl" };
                assert_eq!(first_arg, Some(expected_binary));
            }
            assert!(
                !tenant
                    .statefulset_needs_update_with_tls_plan(&baseline, &pool, &tls)
                    .unwrap()
            );

            tenant.spec.readiness_probe = Some(ReadinessProbeConfig {
                initial_delay_seconds: Some(2),
                timeout_seconds: Some(8),
                period_seconds: Some(15),
                failure_threshold: Some(4),
                success_threshold: Some(2),
            });
            assert!(
                tenant
                    .statefulset_needs_update_with_tls_plan(&baseline, &pool, &tls)
                    .unwrap()
            );
            let configured = tenant.new_statefulset_with_tls_plan(&pool, &tls).unwrap();
            let container = &configured
                .spec
                .as_ref()
                .unwrap()
                .template
                .spec
                .as_ref()
                .unwrap()
                .containers[0];
            let probe = container.readiness_probe.as_ref().unwrap();
            assert_eq!(probe.exec, baseline_probe.exec);
            assert_eq!(probe.tcp_socket, baseline_probe.tcp_socket);
            assert_eq!(container.liveness_probe, baseline_container.liveness_probe);
            assert_eq!(container.startup_probe, baseline_container.startup_probe);
            assert_eq!(
                [
                    probe.initial_delay_seconds,
                    probe.timeout_seconds,
                    probe.period_seconds,
                    probe.failure_threshold,
                    probe.success_threshold,
                ],
                [2, 8, 15, 4, 2].map(Some)
            );
            assert!(
                !tenant
                    .statefulset_needs_update_with_tls_plan(&configured, &pool, &tls)
                    .unwrap()
            );

            let mut changed_handler = probe.clone();
            if let Some(exec) = changed_handler.exec.as_mut() {
                exec.command = Some(vec!["true".to_string()]);
            }
            if let Some(tcp) = changed_handler.tcp_socket.as_mut() {
                tcp.port = k8s_openapi::apimachinery::pkg::util::intstr::IntOrString::Int(9001);
            }
            assert!(!readiness_probes_equal(Some(&changed_handler), Some(probe)));
            tenant.spec.readiness_probe = None;
            assert!(
                tenant
                    .statefulset_needs_update_with_tls_plan(&configured, &pool, &tls)
                    .unwrap()
            );
        }
    }

    #[test]
    fn readiness_probe_invalid_timing_prevents_statefulset_rendering() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.readiness_probe = Some(ReadinessProbeConfig {
            timeout_seconds: Some(0),
            ..Default::default()
        });
        let error = tenant
            .new_statefulset(&tenant.spec.pools[0])
            .expect_err("invalid readiness timing must not reach the Pod template");
        assert!(matches!(
            error,
            crate::types::error::Error::InvalidReadinessProbe { name, message }
                if name == "test-tenant" && message.contains("timeoutSeconds")
        ));
    }

    #[test]
    fn readiness_probe_timing_changes_and_removal_require_statefulset_updates() {
        for (field, value) in [
            ("initialDelaySeconds", 2),
            ("timeoutSeconds", 8),
            ("periodSeconds", 15),
            ("failureThreshold", 4),
            ("successThreshold", 2),
        ] {
            let mut tenant = crate::tests::create_test_tenant(None, None);
            let existing = tenant
                .new_statefulset(&tenant.spec.pools[0])
                .expect("default StatefulSet should render");
            tenant.spec.readiness_probe = Some(
                serde_json::from_value(serde_json::json!({ field: value }))
                    .expect("readiness configuration should deserialize"),
            );
            assert!(
                tenant
                    .statefulset_needs_update(&existing, &tenant.spec.pools[0])
                    .unwrap(),
                "changing {field} must update the StatefulSet"
            );
            let configured = tenant
                .new_statefulset(&tenant.spec.pools[0])
                .expect("configured StatefulSet should render");
            assert!(
                !tenant
                    .statefulset_needs_update(&configured, &tenant.spec.pools[0])
                    .unwrap()
            );
            tenant.spec.readiness_probe = None;
            assert!(
                tenant
                    .statefulset_needs_update(&configured, &tenant.spec.pools[0])
                    .unwrap(),
                "removing {field} must restore the operator default"
            );
        }
    }

    #[test]
    fn readiness_probe_comparison_uses_kubernetes_defaults_for_existing_objects() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        let mut existing = tenant
            .new_statefulset(&tenant.spec.pools[0])
            .expect("StatefulSet should render");
        let container = &mut existing
            .spec
            .as_mut()
            .unwrap()
            .template
            .spec
            .as_mut()
            .unwrap()
            .containers[0];
        let mut probe = http_probe("/health/ready", "HTTP");
        probe.timeout_seconds = Some(5);
        container.readiness_probe = Some(probe);
        assert!(
            !tenant
                .statefulset_needs_update(&existing, &tenant.spec.pools[0])
                .unwrap(),
            "omitted Kubernetes defaults must not cause repeated updates"
        );

        existing
            .spec
            .as_mut()
            .unwrap()
            .template
            .spec
            .as_mut()
            .unwrap()
            .containers[0]
            .readiness_probe
            .as_mut()
            .unwrap()
            .timeout_seconds = None;
        assert!(
            tenant
                .statefulset_needs_update(&existing, &tenant.spec.pools[0])
                .unwrap(),
            "the historical one-second timeout must receive the new default"
        );
        tenant.spec.readiness_probe = Some(ReadinessProbeConfig {
            timeout_seconds: Some(1),
            ..Default::default()
        });
        assert!(
            !tenant
                .statefulset_needs_update(&existing, &tenant.spec.pools[0])
                .unwrap(),
            "an explicit one-second timeout must match the Kubernetes default"
        );
        existing
            .spec
            .as_mut()
            .unwrap()
            .template
            .spec
            .as_mut()
            .unwrap()
            .containers[0]
            .readiness_probe = None;
        assert!(
            tenant
                .statefulset_needs_update(&existing, &tenant.spec.pools[0])
                .unwrap(),
            "a missing readiness probe must be restored"
        );
    }

    #[test]
    fn readiness_probe_comparison_preserves_unmanaged_http_fields() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        let mut existing = tenant
            .new_statefulset(&tenant.spec.pools[0])
            .expect("StatefulSet should render");
        let probe = existing
            .spec
            .as_mut()
            .unwrap()
            .template
            .spec
            .as_mut()
            .unwrap()
            .containers[0]
            .readiness_probe
            .as_mut()
            .unwrap();
        let http_get = probe.http_get.as_mut().unwrap();
        http_get.host = Some("127.0.0.1".to_string());
        http_get.http_headers = Some(vec![corev1::HTTPHeader {
            name: "X-Probe-Source".to_string(),
            value: "external-manager".to_string(),
        }]);
        probe.timeout_seconds = Some(8);
        assert!(
            tenant
                .statefulset_needs_update(&existing, &tenant.spec.pools[0])
                .unwrap(),
            "external fields must not hide changes to managed timing"
        );

        tenant.spec.readiness_probe = Some(ReadinessProbeConfig {
            timeout_seconds: Some(8),
            ..Default::default()
        });
        assert!(
            !tenant
                .statefulset_needs_update(&existing, &tenant.spec.pools[0])
                .unwrap(),
            "matching managed fields must converge with external HTTP fields present"
        );
    }

    #[test]
    fn readiness_probe_comparison_tracks_managed_http_fields() {
        let desired = http_probe("/health/ready", "HTTP");
        let mut changed_port = desired.clone();
        changed_port.http_get.as_mut().unwrap().port =
            k8s_openapi::apimachinery::pkg::util::intstr::IntOrString::Int(9001);
        for existing in [
            http_probe("/health", "HTTP"),
            http_probe("/health/ready", "HTTPS"),
            changed_port,
        ] {
            assert!(
                !readiness_probes_equal(Some(&existing), Some(&desired)),
                "managed endpoint changes must require an update"
            );
        }

        let mut default_scheme = desired.clone();
        default_scheme.http_get.as_mut().unwrap().scheme = None;
        assert!(
            readiness_probes_equal(Some(&default_scheme), Some(&desired)),
            "an omitted scheme uses Kubernetes' HTTP default"
        );
    }

    #[test]
    fn readiness_probe_comparison_detects_missing_or_replaced_http_handler() {
        let desired = http_probe("/health/ready", "HTTP");
        for existing in [
            corev1::Probe::default(),
            corev1::Probe {
                exec: Some(corev1::ExecAction {
                    command: Some(vec!["true".to_string()]),
                }),
                ..Default::default()
            },
        ] {
            assert!(
                !readiness_probes_equal(Some(&existing), Some(&desired)),
                "a missing or replaced HTTP handler must require an update"
            );
        }
        assert!(!readiness_probes_equal(None, Some(&desired)));
        assert!(!readiness_probes_equal(Some(&desired), None));
        assert!(readiness_probes_equal(None, None));
    }

    // Test: StatefulSet diff detection - no changes needed
    #[test]
    fn test_statefulset_no_update_needed() {
        let tenant = crate::tests::create_test_tenant(None, None);
        let pool = &tenant.spec.pools[0];

        let statefulset = tenant
            .new_statefulset(pool)
            .expect("Should create StatefulSet");

        // Check if update is needed comparing StatefulSet to itself
        let needs_update = tenant
            .statefulset_needs_update(&statefulset, pool)
            .expect("Should check update need");

        assert!(
            !needs_update,
            "StatefulSet should not need update when comparing to itself"
        );
    }

    #[test]
    fn test_statefulset_container_security_context_change_detected() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        let statefulset = tenant
            .new_statefulset(&tenant.spec.pools[0])
            .expect("Should create StatefulSet");

        tenant.spec.container_security_context = Some(corev1::SecurityContext {
            read_only_root_filesystem: Some(true),
            ..Default::default()
        });

        let needs_update = tenant
            .statefulset_needs_update(&statefulset, &tenant.spec.pools[0])
            .expect("Should check update need");

        assert!(needs_update, "Container security changes should roll Pods");
    }

    #[test]
    fn empty_security_context_delegation_triggers_statefulset_update() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        let statefulset = tenant
            .new_statefulset(&tenant.spec.pools[0])
            .expect("Should create StatefulSet with defaults");

        tenant.spec.security_context = Some(PodSecurityContextOverride::default());
        tenant.spec.container_security_context = Some(corev1::SecurityContext::default());

        let needs_update = tenant
            .statefulset_needs_update(&statefulset, &tenant.spec.pools[0])
            .expect("Should compare delegated security contexts");

        assert!(
            needs_update,
            "Delegating UID/GID and container defaults should roll Pods"
        );
    }

    #[test]
    fn removing_empty_delegation_triggers_statefulset_update() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.security_context = Some(PodSecurityContextOverride::default());
        tenant.spec.container_security_context = Some(corev1::SecurityContext::default());
        let statefulset = tenant
            .new_statefulset(&tenant.spec.pools[0])
            .expect("Should create delegated StatefulSet");

        tenant.spec.security_context = None;
        tenant.spec.container_security_context = None;

        let needs_update = tenant
            .statefulset_needs_update(&statefulset, &tenant.spec.pools[0])
            .expect("Should compare restored operator defaults");

        assert!(
            needs_update,
            "Removing delegation should restore defaults and roll Pods"
        );
    }

    #[test]
    fn test_statefulset_without_container_security_defaults_needs_update() {
        let tenant = crate::tests::create_test_tenant(None, None);
        let pool = &tenant.spec.pools[0];
        let mut statefulset = tenant
            .new_statefulset(pool)
            .expect("Should create StatefulSet");
        statefulset
            .spec
            .as_mut()
            .and_then(|spec| spec.template.spec.as_mut())
            .expect("Pod template should have spec")
            .containers[0]
            .security_context = None;

        let needs_update = tenant
            .statefulset_needs_update(&statefulset, pool)
            .expect("Should check update need");

        assert!(
            needs_update,
            "Legacy StatefulSets should receive safe defaults"
        );
    }

    // Test: StatefulSet diff detection - image change
    #[test]
    fn test_statefulset_image_change_detected() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.image = Some("rustfs:v1".to_string());
        let pool = &tenant.spec.pools[0];

        let statefulset = tenant
            .new_statefulset(pool)
            .expect("Should create StatefulSet");

        // Change image
        tenant.spec.image = Some("rustfs:v2".to_string());

        let needs_update = tenant
            .statefulset_needs_update(&statefulset, pool)
            .expect("Should check update need");

        assert!(
            needs_update,
            "StatefulSet should need update when image changes"
        );
    }

    // Test: StatefulSet diff detection - image pull secret add
    #[test]
    fn test_statefulset_image_pull_secret_add_detected() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        let pool = &tenant.spec.pools[0];

        let statefulset = tenant
            .new_statefulset(pool)
            .expect("Should create StatefulSet");

        tenant.spec.image_pull_secret = Some(image_pull_secret("registry-cred"));

        let needs_update = tenant
            .statefulset_needs_update(&statefulset, pool)
            .expect("Should check update need");

        assert!(
            needs_update,
            "StatefulSet should need update when image pull secret is added"
        );
    }

    // Test: StatefulSet diff detection - image pull secret change
    #[test]
    fn test_statefulset_image_pull_secret_change_detected() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.image_pull_secret = Some(image_pull_secret("old-registry-cred"));
        let pool = &tenant.spec.pools[0];

        let statefulset = tenant
            .new_statefulset(pool)
            .expect("Should create StatefulSet");

        tenant.spec.image_pull_secret = Some(image_pull_secret("new-registry-cred"));

        let needs_update = tenant
            .statefulset_needs_update(&statefulset, pool)
            .expect("Should check update need");

        assert!(
            needs_update,
            "StatefulSet should need update when image pull secret changes"
        );
    }

    // Test: StatefulSet diff detection - image pull secret removal
    #[test]
    fn test_statefulset_image_pull_secret_removal_detected() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.image_pull_secret = Some(image_pull_secret("registry-cred"));
        let pool = &tenant.spec.pools[0];

        let statefulset = tenant
            .new_statefulset(pool)
            .expect("Should create StatefulSet");

        tenant.spec.image_pull_secret = None;

        let needs_update = tenant
            .statefulset_needs_update(&statefulset, pool)
            .expect("Should check update need");

        assert!(
            needs_update,
            "StatefulSet should need update when image pull secret is removed"
        );
    }

    // Test: StatefulSet diff detection - replicas change
    #[test]
    fn test_statefulset_replicas_change_detected() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.pools[0].servers = 4;
        let pool = &tenant.spec.pools[0];

        let statefulset = tenant
            .new_statefulset(pool)
            .expect("Should create StatefulSet");

        // Change replicas
        tenant.spec.pools[0].servers = 6;
        let pool = &tenant.spec.pools[0];

        let needs_update = tenant
            .statefulset_needs_update(&statefulset, pool)
            .expect("Should check update need");

        assert!(
            needs_update,
            "StatefulSet should need update when replicas change"
        );
    }

    // Test: StatefulSet diff detection - environment variable change
    #[test]
    fn test_statefulset_env_change_detected() {
        use k8s_openapi::api::core::v1 as corev1;

        let mut tenant = crate::tests::create_test_tenant(None, None);
        let pool = &tenant.spec.pools[0];

        let statefulset = tenant
            .new_statefulset(pool)
            .expect("Should create StatefulSet");

        // Add environment variable
        tenant.spec.env = vec![corev1::EnvVar {
            name: "NEW_VAR".to_string(),
            value: Some("value".to_string()),
            ..Default::default()
        }];

        let needs_update = tenant
            .statefulset_needs_update(&statefulset, pool)
            .expect("Should check update need");

        assert!(
            needs_update,
            "StatefulSet should need update when env vars change"
        );
    }

    #[test]
    fn test_statefulset_rpc_secret_change_detected() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.rpc_secret = Some(RpcSecretRef {
            name: "tenant-rpc-auth".to_string(),
            key: "rpc-secret".to_string(),
        });
        let pool = &tenant.spec.pools[0];
        let statefulset = tenant
            .new_statefulset(pool)
            .expect("Should create StatefulSet");

        tenant.spec.rpc_secret.as_mut().unwrap().name = "rotated-rpc-auth".to_string();

        let needs_update = tenant
            .statefulset_needs_update(&statefulset, pool)
            .expect("Should check update need");

        assert!(
            needs_update,
            "StatefulSet should need update when the RPC Secret reference changes"
        );
    }

    #[test]
    fn test_statefulset_oidc_extra_ca_secret_change_detected() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.oidc = Some(OidcConfig {
            extra_ca_cert_secret_ref: Some(OidcExtraCaCertSecretRef {
                name: "old-oidc-ca".to_string(),
                key: "ca.crt".to_string(),
            }),
        });
        let pool = &tenant.spec.pools[0];
        let statefulset = tenant
            .new_statefulset(pool)
            .expect("Should create StatefulSet");

        tenant
            .spec
            .oidc
            .as_mut()
            .unwrap()
            .extra_ca_cert_secret_ref
            .as_mut()
            .unwrap()
            .name = "new-oidc-ca".to_string();

        let needs_update = tenant
            .statefulset_needs_update(&statefulset, pool)
            .expect("Should check update need");

        assert!(
            needs_update,
            "StatefulSet should need update when the OIDC extra CA Secret reference changes"
        );
    }

    // Test: StatefulSet diff detection - resources change
    #[test]
    fn test_statefulset_resources_change_detected() {
        use k8s_openapi::api::core::v1 as corev1;

        let mut tenant = crate::tests::create_test_tenant(None, None);
        let pool = &tenant.spec.pools[0];

        let statefulset = tenant
            .new_statefulset(pool)
            .expect("Should create StatefulSet");

        // Add resource requirements
        let mut requests = std::collections::BTreeMap::new();
        requests.insert(
            "cpu".to_string(),
            k8s_openapi::apimachinery::pkg::api::resource::Quantity("2".to_string()),
        );

        tenant.spec.pools[0].scheduling.resources = Some(corev1::ResourceRequirements {
            requests: Some(requests),
            limits: None,
            claims: None,
        });
        let pool = &tenant.spec.pools[0];

        let needs_update = tenant
            .statefulset_needs_update(&statefulset, pool)
            .expect("Should check update need");

        assert!(
            needs_update,
            "StatefulSet should need update when resources change"
        );
    }

    // Test: StatefulSet validation - selector change rejected
    #[test]
    fn test_statefulset_selector_change_rejected() {
        let tenant = crate::tests::create_test_tenant(None, None);
        let pool = &tenant.spec.pools[0];

        let mut statefulset = tenant
            .new_statefulset(pool)
            .expect("Should create StatefulSet");

        // Modify selector (immutable field)
        if let Some(ref mut spec) = statefulset.spec
            && let Some(ref mut labels) = spec.selector.match_labels
        {
            labels.insert("modified".to_string(), "true".to_string());
        }

        // Validation should fail
        let result = tenant.validate_statefulset_update(&statefulset, pool);

        assert!(
            result.is_err(),
            "Validation should fail when selector changes"
        );

        let err = result.unwrap_err();
        match err {
            crate::types::error::Error::ImmutableFieldModified { field, .. } => {
                assert_eq!(
                    field, "spec.selector",
                    "Error should indicate selector field"
                );
            }
            _ => panic!("Expected ImmutableFieldModified error"),
        }
    }

    // Test: StatefulSet validation - serviceName change rejected
    #[test]
    fn test_statefulset_service_name_change_rejected() {
        let tenant = crate::tests::create_test_tenant(None, None);
        let pool = &tenant.spec.pools[0];

        let mut statefulset = tenant
            .new_statefulset(pool)
            .expect("Should create StatefulSet");

        // Modify serviceName (immutable field)
        if let Some(ref mut spec) = statefulset.spec {
            spec.service_name = Some("different-service".to_string());
        }

        // Validation should fail
        let result = tenant.validate_statefulset_update(&statefulset, pool);

        assert!(
            result.is_err(),
            "Validation should fail when serviceName changes"
        );

        let err = result.unwrap_err();
        match err {
            crate::types::error::Error::ImmutableFieldModified { field, .. } => {
                assert_eq!(
                    field, "spec.serviceName",
                    "Error should indicate serviceName field"
                );
            }
            _ => panic!("Expected ImmutableFieldModified error"),
        }
    }

    // Test: StatefulSet validation - volumesPerServer change rejected
    #[test]
    fn test_statefulset_volumes_per_server_change_rejected() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.pools[0].persistence.volumes_per_server = 2;
        let pool = &tenant.spec.pools[0];

        let statefulset = tenant
            .new_statefulset(pool)
            .expect("Should create StatefulSet");

        // Change volumesPerServer (would modify volumeClaimTemplates - immutable)
        tenant.spec.pools[0].persistence.volumes_per_server = 4;
        let pool = &tenant.spec.pools[0];

        // Validation should fail
        let result = tenant.validate_statefulset_update(&statefulset, pool);

        assert!(
            result.is_err(),
            "Validation should fail when volumesPerServer changes"
        );

        let err = result.unwrap_err();
        match err {
            crate::types::error::Error::ImmutableFieldModified { field, message, .. } => {
                assert_eq!(
                    field, "spec.volumeClaimTemplates",
                    "Error should indicate volumeClaimTemplates field"
                );
                assert!(
                    message.contains("volumesPerServer"),
                    "Error message should mention volumesPerServer"
                );
            }
            _ => panic!("Expected ImmutableFieldModified error"),
        }
    }

    #[test]
    fn test_statefulset_storage_request_change_rejected() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        let pool = &tenant.spec.pools[0];
        let statefulset = tenant
            .new_statefulset(pool)
            .expect("Should create StatefulSet");

        tenant.spec.pools[0].persistence.volume_claim_template =
            Some(volume_claim_template_spec("20Gi", &["ReadWriteOnce"]));
        let pool = &tenant.spec.pools[0];

        let err = tenant
            .validate_statefulset_update(&statefulset, pool)
            .expect_err("Validation should reject storage request changes");

        match err {
            crate::types::error::Error::ImmutableFieldModified { field, message, .. } => {
                assert_eq!(
                    field,
                    "spec.volumeClaimTemplates[0].spec.resources.requests.storage"
                );
                assert!(message.contains("10Gi"));
                assert!(message.contains("20Gi"));
                assert!(message.contains("add a new pool"));
            }
            _ => panic!("Expected ImmutableFieldModified error"),
        }
    }

    #[test]
    fn test_statefulset_semantically_equal_storage_requests_allowed() {
        for (tenant_storage, persisted_storage) in [("1024Mi", "1Gi"), ("1.5Gi", "1536Mi")] {
            let mut tenant = crate::tests::create_test_tenant(None, None);
            tenant.spec.pools[0].persistence.volume_claim_template = Some(
                volume_claim_template_spec(tenant_storage, &["ReadWriteOnce"]),
            );
            let pool = &tenant.spec.pools[0];
            let mut statefulset = tenant
                .new_statefulset(pool)
                .expect("Should create StatefulSet");

            statefulset
                .spec
                .as_mut()
                .and_then(|spec| spec.volume_claim_templates.as_mut())
                .and_then(|templates| templates.first_mut())
                .and_then(|template| template.spec.as_mut())
                .and_then(|spec| spec.resources.as_mut())
                .and_then(|resources| resources.requests.as_mut())
                .and_then(|requests| requests.get_mut("storage"))
                .expect("StatefulSet should contain a storage request")
                .0 = persisted_storage.to_string();

            tenant
                .validate_statefulset_update(&statefulset, pool)
                .expect("Semantically equal storage requests should be allowed");
        }
    }

    #[test]
    fn test_quantity_semantic_comparison_preserves_integer_precision() {
        let existing = Quantity("9223372036854775806".to_string());
        let desired = Quantity("9223372036854775807".to_string());

        assert!(!quantities_semantically_equal(
            Some(&existing),
            Some(&desired)
        ));
    }

    #[test]
    fn test_quantity_semantic_comparison_handles_kubernetes_formats() {
        for (existing, desired) in [
            ("1024Mi", "1Gi"),
            ("1.5Gi", "1536Mi"),
            ("1000M", "1G"),
            ("1e3", "1k"),
            (".5Gi", "512Mi"),
            ("0.1n", "1n"),
        ] {
            assert!(quantities_semantically_equal(
                Some(&Quantity(existing.to_string())),
                Some(&Quantity(desired.to_string()))
            ));
        }

        assert!(!quantities_semantically_equal(
            Some(&Quantity("1000Mi".to_string())),
            Some(&Quantity("1Gi".to_string()))
        ));
        assert!(!quantities_semantically_equal(
            Some(&Quantity("0invalid".to_string())),
            Some(&Quantity("0".to_string()))
        ));
    }

    #[test]
    fn test_statefulset_access_modes_change_rejected() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        let pool = &tenant.spec.pools[0];
        let statefulset = tenant
            .new_statefulset(pool)
            .expect("Should create StatefulSet");

        tenant.spec.pools[0].persistence.volume_claim_template =
            Some(volume_claim_template_spec("10Gi", &["ReadWriteMany"]));
        let pool = &tenant.spec.pools[0];

        let err = tenant
            .validate_statefulset_update(&statefulset, pool)
            .expect_err("Validation should reject access mode changes");

        match err {
            crate::types::error::Error::ImmutableFieldModified { field, message, .. } => {
                assert_eq!(field, "spec.volumeClaimTemplates[0].spec.accessModes");
                assert!(message.contains("ReadWriteOnce"));
                assert!(message.contains("ReadWriteMany"));
            }
            _ => panic!("Expected ImmutableFieldModified error"),
        }
    }

    // Test: StatefulSet validation - safe update allowed
    #[test]
    fn test_statefulset_safe_update_allowed() {
        let mut tenant = crate::tests::create_test_tenant(None, None);
        tenant.spec.image = Some("rustfs:v1".to_string());
        let pool = &tenant.spec.pools[0];

        let statefulset = tenant
            .new_statefulset(pool)
            .expect("Should create StatefulSet");

        // Change image (safe update)
        tenant.spec.image = Some("rustfs:v2".to_string());

        // Validation should pass
        let result = tenant.validate_statefulset_update(&statefulset, pool);

        assert!(
            result.is_ok(),
            "Validation should pass for safe updates like image changes"
        );
    }
}
