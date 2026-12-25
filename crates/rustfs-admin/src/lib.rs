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

use std::{collections::BTreeMap, time::Duration};

use reqwest::{Certificate, Client as HttpClient, Identity, Response, StatusCode};

/// admin_ops: tenant admin operations (user/policy APIs).
#[path = "admin_ops.rs"]
mod admin_ops;
/// core_ops: shared request signing/dispatch internals.
#[path = "core_ops.rs"]
mod core_ops;
/// helpers: credential parsing, signing/hash utilities and parsers.
#[path = "helpers.rs"]
mod helpers;
pub use helpers::redact_sensitive_pairs;
/// pool_ops: pool lifecycle and status operations.
#[path = "pool_ops.rs"]
mod pool_ops;
/// s3_ops: bucket/object-lock operations for S3-compatible endpoints.
#[path = "s3_ops.rs"]
mod s3_ops;
pub use s3_ops::{
    BucketEncryptionAlgorithm, BucketEncryptionConfiguration,
    BucketLifecycleAbortIncompleteMultipartUpload, BucketLifecycleConfiguration,
    BucketLifecycleExpiration, BucketLifecycleNoncurrentVersionTransition, BucketLifecycleRule,
    BucketLifecycleRuleStatus, BucketLifecycleTransition, BucketObjectLockConfiguration,
    BucketObjectLockDefaultRetention, BucketObjectLockRetentionMode,
    BucketObjectLockRetentionPeriod, BucketVersioningState, BucketVersioningUpdate,
    canonicalize_bucket_lifecycle_xml,
};
/// sts_ops: temporary credential flows.
#[path = "sts_ops.rs"]
mod sts_ops;
const FORM_CONTENT_TYPE: &str = "application/x-www-form-urlencoded";
const ASSUME_ROLE_PATH: &str = "/";
const STS_SIGNING_SERVICE: &str = "sts";
const JSON_CONTENT_TYPE: &str = "application/json";
const ADD_USER_PATH: &str = "/rustfs/admin/v3/add-user";
const REMOVE_USER_PATH: &str = "/rustfs/admin/v3/remove-user";
const USER_INFO_PATH: &str = "/rustfs/admin/v3/user-info";
const SET_POLICY_PATH: &str = "/rustfs/admin/v3/set-policy";
const LIST_CANNED_POLICIES_PATH: &str = "/rustfs/admin/v3/list-canned-policies";
const ADD_CANNED_POLICY_PATH: &str = "/rustfs/admin/v3/add-canned-policy";
const INFO_CANNED_POLICY_PATH: &str = "/rustfs/admin/v3/info-canned-policy";
const SERVER_INFO_PATH: &str = "/rustfs/admin/v3/info";
const TIER_PATH: &str = "/rustfs/admin/v3/tier";
const POOLS_LIST_PATH: &str = "/rustfs/admin/v3/pools/list";
const POOLS_STATUS_PATH: &str = "/rustfs/admin/v3/pools/status";
const POOLS_DECOMMISSION_PATH: &str = "/rustfs/admin/v3/pools/decommission";
const POOLS_CANCEL_PATH: &str = "/rustfs/admin/v3/pools/cancel";
const ADMIN_SIGNING_SERVICE: &str = "s3";
const ADMIN_HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const ADMIN_HTTP_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_UPSTREAM_ERROR_BODY_BYTES: usize = 8 * 1024;
const MAX_UPSTREAM_ERROR_DETAIL_CHARS: usize = 512;

/// Credentials read from Tenant `.spec.credsSecret`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RustfsCredentials {
    pub access_key: String,
    pub secret_key: String,
}

#[derive(Debug, Clone, serde::Deserialize, PartialEq)]
pub struct RustfsPoolListItem {
    pub id: usize,
    #[serde(rename = "cmdline")]
    pub cmd_line: String,
    #[serde(rename = "lastUpdate")]
    pub last_update: String,
    #[serde(rename = "totalSize")]
    pub total_size: Option<u64>,
    #[serde(rename = "currentSize")]
    pub current_size: Option<u64>,
    #[serde(rename = "usedSize")]
    pub used_size: Option<u64>,
    pub used: Option<f64>,
    pub status: String,
    #[serde(rename = "decommissionInfo")]
    pub decommission: Option<RustfsPoolDecommissionInfo>,
}

#[derive(Debug, Clone, serde::Deserialize, PartialEq)]
pub struct RustfsPoolStatus {
    pub id: usize,
    #[serde(rename = "cmdline")]
    pub cmd_line: String,
    #[serde(rename = "lastUpdate")]
    pub last_update: String,
    #[serde(rename = "decommissionInfo")]
    pub decommission: Option<RustfsPoolDecommissionInfo>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CreateBucketResult {
    Created,
    /// The caller's own credentials already own this bucket (S3
    /// `BucketAlreadyOwnedByYou`) — safe to treat as an idempotent retry.
    AlreadyOwnedByYou,
    /// A different account owns this bucket name (S3 `BucketAlreadyExists`) —
    /// never treat this as a successful retry.
    AlreadyExists,
}

/// Subset of `/rustfs/admin/v3/user-info` used by COSI grant ownership checks.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RustfsUserInfo {
    pub policy_names: Vec<String>,
}

/// Non-secret settings of an S3-style remote tier (`s3`, `rustfs` and `minio` backends).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RustfsTierConfig {
    pub tier_type: String,
    pub name: String,
    pub endpoint: String,
    pub bucket: String,
    pub prefix: String,
    pub region: String,
}

/// Remote tier listed by `GET /rustfs/admin/v3/tier`. The secret key is never kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RustfsTier {
    pub config: RustfsTierConfig,
    pub access_key: String,
}

#[derive(Debug, Clone, Default, serde::Deserialize, PartialEq)]
pub struct RustfsPoolDecommissionInfo {
    #[serde(rename = "startTime")]
    pub start_time: Option<String>,
    #[serde(rename = "startSize")]
    pub start_size: Option<u64>,
    #[serde(rename = "totalSize")]
    pub total_size: Option<u64>,
    #[serde(rename = "currentSize")]
    pub current_size: Option<u64>,
    pub complete: Option<bool>,
    pub failed: Option<bool>,
    pub canceled: Option<bool>,
    #[serde(rename = "objectsDecommissioned")]
    pub objects_decommissioned: Option<u64>,
    #[serde(rename = "objectsDecommissionedFailed")]
    pub objects_decommissioned_failed: Option<u64>,
    #[serde(rename = "bytesDecommissioned")]
    pub bytes_decommissioned: Option<u64>,
    #[serde(rename = "bytesDecommissionedFailed")]
    pub bytes_decommissioned_failed: Option<u64>,
}

#[derive(Debug, Clone, Default, serde::Deserialize, PartialEq)]
pub struct RustfsServerInfo {
    #[serde(default)]
    pub usage: Option<RustfsServerUsage>,
    #[serde(default)]
    pub backend: Option<RustfsErasureBackend>,
    #[serde(default)]
    pub pools: Option<BTreeMap<String, BTreeMap<String, RustfsErasureSetInfo>>>,
    #[serde(default)]
    pub servers: Vec<RustfsServerProperties>,
}

#[derive(Debug, Clone, Default, serde::Deserialize, PartialEq)]
pub struct RustfsServerProperties {
    #[serde(default)]
    pub endpoint: String,
    #[serde(default)]
    pub drives: Vec<RustfsDriveInfo>,
}

/// Erasure placement of one drive as reported by `/rustfs/admin/v3/info`.
#[derive(Debug, Clone, Default, serde::Deserialize, PartialEq)]
pub struct RustfsDriveInfo {
    #[serde(default)]
    pub endpoint: String,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub pool_index: Option<i32>,
    #[serde(default)]
    pub set_index: Option<i32>,
}

#[derive(Debug, Clone, serde::Deserialize, PartialEq)]
struct RustfsServerInfoResponse {
    pub info: RustfsServerInfo,
}

#[derive(Debug, Clone, Default, serde::Deserialize, PartialEq)]
pub struct RustfsServerUsage {
    #[serde(default)]
    pub size: u64,
}

#[derive(Debug, Clone, Default, serde::Deserialize, PartialEq)]
pub struct RustfsErasureBackend {
    #[serde(default, rename = "onlineDisks")]
    pub online_disks: u64,
    #[serde(default, rename = "offlineDisks")]
    pub offline_disks: u64,
    #[serde(default, rename = "standardSCParity", alias = "StandardSCParity")]
    pub standard_sc_parity: Option<u64>,
    #[serde(default, rename = "totalSets")]
    pub total_sets: Vec<u64>,
    #[serde(default, rename = "totalDrivesPerSet", alias = "drivesPerSet")]
    pub drives_per_set: Vec<u64>,
}

#[derive(Debug, Clone, Default, serde::Deserialize, PartialEq)]
pub struct RustfsErasureSetInfo {
    #[serde(default, rename = "rawUsage")]
    pub raw_usage: u64,
    #[serde(default, rename = "rawCapacity")]
    pub raw_capacity: u64,
    #[serde(default)]
    pub usage: u64,
    #[serde(default, rename = "objectsCount")]
    pub objects_count: u64,
    #[serde(default, rename = "healDisks")]
    pub heal_disks: u64,
}

/// Temporary credentials returned by RustFS STS AssumeRole.
#[derive(Debug, Clone)]
pub struct RustfsStsCredentials {
    pub access_key_id: String,
    pub secret_access_key: String,
    pub session_token: String,
    pub expiration: String,
}

/// Error type for RustFS admin/STS client operations.
#[derive(Debug)]
pub enum RustfsClientError {
    MissingTenantNamespace,
    MissingCredsSecret,
    MissingCredentialKey {
        key: &'static str,
    },
    EmptyCredentialValue {
        key: &'static str,
    },
    InvalidCredentialValue {
        key: &'static str,
    },
    TenantSecretLookupFailed,
    InvalidPolicyName,
    InvalidTierName,
    InvalidPolicyDocument,
    TenantTlsRequired,
    TenantTlsNotReady,
    TenantTlsClientCertificateRequired,
    MissingTenantTlsCaKey {
        secret: String,
        key: String,
    },
    TenantTlsCaSecretLookupFailed {
        secret: String,
    },
    InvalidTenantTlsCa,
    TlsClientBuildFailed,
    RequestBuildFailed,
    RequestFailed,
    UnexpectedStatus {
        status: StatusCode,
        detail: Option<String>,
    },
    InvalidBucketVersioningResponse,
    InvalidObjectLockConfigurationResponse,
    InvalidBucketEncryptionResponse,
    InvalidLifecycleConfigurationResponse,
    ParseResponseFailed,
    SigningFailed,
}

impl std::fmt::Display for RustfsClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingTenantNamespace => write!(f, "tenant namespace is missing"),
            Self::MissingCredsSecret => write!(f, "tenant credsSecret is missing"),
            Self::MissingCredentialKey { key } => write!(f, "secret key missing: {key}"),
            Self::EmptyCredentialValue { key } => write!(f, "secret key empty: {key}"),
            Self::InvalidCredentialValue { key } => {
                write!(f, "secret key is not valid utf8: {key}")
            }
            Self::TenantSecretLookupFailed => {
                write!(f, "failed to load tenant credential secret")
            }
            Self::InvalidPolicyName => write!(f, "invalid policy name"),
            Self::InvalidTierName => write!(f, "invalid tier name"),
            Self::InvalidPolicyDocument => write!(f, "failed to parse canned policy response"),
            Self::TenantTlsRequired => write!(f, "STS requires a TLS-enabled tenant"),
            Self::TenantTlsNotReady => write!(f, "tenant TLS status is not ready"),
            Self::TenantTlsClientCertificateRequired => {
                write!(f, "tenant TLS requires a client certificate")
            }
            Self::MissingTenantTlsCaKey { secret, key } => {
                write!(f, "tenant TLS CA secret {secret} missing key {key}")
            }
            Self::TenantTlsCaSecretLookupFailed { secret } => {
                write!(f, "failed to load tenant TLS CA secret {secret}")
            }
            Self::InvalidTenantTlsCa => write!(f, "tenant TLS CA is not a valid PEM bundle"),
            Self::TlsClientBuildFailed => write!(f, "failed to build TLS HTTP client"),
            Self::RequestBuildFailed => write!(f, "failed to construct request"),
            Self::RequestFailed => write!(f, "request failed"),
            Self::UnexpectedStatus { status, detail } => {
                write!(f, "upstream returned {status}")?;
                if let Some(detail) = detail {
                    write!(f, ": {detail}")?;
                }
                Ok(())
            }
            Self::InvalidLifecycleConfigurationResponse => {
                write!(f, "invalid bucket lifecycle configuration response")
            }
            Self::InvalidBucketVersioningResponse => {
                write!(f, "invalid bucket versioning response")
            }
            Self::InvalidObjectLockConfigurationResponse => {
                write!(f, "invalid bucket Object Lock configuration response")
            }
            Self::InvalidBucketEncryptionResponse => {
                write!(f, "invalid bucket encryption configuration response")
            }
            Self::ParseResponseFailed => write!(f, "failed to parse AssumeRole response"),
            Self::SigningFailed => write!(f, "failed to compute request signature"),
        }
    }
}

impl std::error::Error for RustfsClientError {}

impl RustfsClientError {
    /// Whether this error represents an upstream HTTP 404, so callers can
    /// classify e.g. "missing external policy" structurally instead of by
    /// matching substrings of the (possibly redacted) rendered message.
    pub fn is_not_found(&self) -> bool {
        matches!(self, Self::UnexpectedStatus { status, .. } if *status == StatusCode::NOT_FOUND)
    }

    /// Whether RustFS answered HTTP 409, e.g. a tier whose remote prefix already holds objects.
    pub fn is_conflict(&self) -> bool {
        matches!(self, Self::UnexpectedStatus { status, .. } if *status == StatusCode::CONFLICT)
    }

    /// Network, timeout, and retryable upstream failures. Permanent configuration and
    /// 4xx semantic errors are not transient.
    pub fn is_transient(&self) -> bool {
        match self {
            Self::RequestFailed
            | Self::TenantTlsNotReady
            | Self::TenantSecretLookupFailed
            | Self::TenantTlsCaSecretLookupFailed { .. }
            | Self::ParseResponseFailed => true,
            Self::UnexpectedStatus { status, .. } => {
                *status == StatusCode::REQUEST_TIMEOUT
                    || *status == StatusCode::TOO_MANY_REQUESTS
                    || *status == StatusCode::TOO_EARLY
                    || status.is_server_error()
            }
            Self::MissingTenantNamespace
            | Self::MissingCredsSecret
            | Self::MissingCredentialKey { .. }
            | Self::EmptyCredentialValue { .. }
            | Self::InvalidCredentialValue { .. }
            | Self::InvalidPolicyName
            | Self::InvalidTierName
            | Self::InvalidPolicyDocument
            | Self::TenantTlsRequired
            | Self::TenantTlsClientCertificateRequired
            | Self::MissingTenantTlsCaKey { .. }
            | Self::InvalidTenantTlsCa
            | Self::TlsClientBuildFailed
            | Self::RequestBuildFailed
            | Self::InvalidBucketVersioningResponse
            | Self::InvalidObjectLockConfigurationResponse
            | Self::InvalidBucketEncryptionResponse
            | Self::InvalidLifecycleConfigurationResponse
            | Self::SigningFailed => false,
        }
    }

    async fn unexpected_response(response: Response) -> Self {
        let status = response.status();
        let (body, truncated) = read_limited_response_body(response).await;
        Self::unexpected_status_with_limited_body(status, &body, truncated)
    }

    async fn limited_response_body(response: Response) -> (String, bool) {
        read_limited_response_body(response).await
    }

    fn unexpected_status_with_limited_body(
        status: StatusCode,
        body: &str,
        body_truncated: bool,
    ) -> Self {
        Self::UnexpectedStatus {
            status,
            detail: summarize_upstream_error_body(body, body_truncated),
        }
    }
}

async fn read_limited_response_body(mut response: Response) -> (String, bool) {
    let mut body = Vec::new();
    let read_limit = MAX_UPSTREAM_ERROR_BODY_BYTES.saturating_add(1);

    loop {
        let remaining = read_limit.saturating_sub(body.len());
        if remaining == 0 {
            break;
        }

        let chunk = match response.chunk().await {
            Ok(Some(chunk)) => chunk,
            Ok(None) => break,
            Err(_) => break,
        };
        if chunk.len() > remaining {
            body.extend_from_slice(&chunk[..remaining]);
            break;
        }
        body.extend_from_slice(&chunk);
    }

    let truncated = body.len() > MAX_UPSTREAM_ERROR_BODY_BYTES;
    if truncated {
        body.truncate(MAX_UPSTREAM_ERROR_BODY_BYTES);
    }

    (String::from_utf8_lossy(&body).into_owned(), truncated)
}

fn summarize_upstream_error_body(body: &str, body_truncated: bool) -> Option<String> {
    let body = body.trim();
    if body.is_empty() {
        return None;
    }

    if let Some(message) = helpers::extract_xml_tag(body, "Message") {
        let message = decode_basic_xml_entities(&message);
        let detail = match helpers::extract_xml_tag(body, "Code") {
            Some(code) if !code.trim().is_empty() => {
                format!("{}: {message}", decode_basic_xml_entities(&code))
            }
            _ => message,
        };
        return Some(sanitize_error_detail(&detail));
    }

    if let Ok(value) = serde_json::from_str::<serde_json::Value>(body)
        && let Some(detail) = summarize_json_error(&value)
    {
        return Some(sanitize_error_detail(&detail));
    }

    if body_truncated {
        return Some(format!(
            "response body exceeded {MAX_UPSTREAM_ERROR_BODY_BYTES} bytes"
        ));
    }

    Some(sanitize_error_detail(body))
}

fn summarize_json_error(value: &serde_json::Value) -> Option<String> {
    if let Some(message) = value.as_str() {
        return Some(message.to_string());
    }

    let object = value.as_object()?;
    let message = ["message", "Message", "error", "Error"]
        .iter()
        .find_map(|key| object.get(*key).and_then(serde_json::Value::as_str))?;
    let code = ["code", "Code"]
        .iter()
        .find_map(|key| object.get(*key).and_then(serde_json::Value::as_str));

    Some(match code {
        Some(code) if !code.trim().is_empty() => format!("{code}: {message}"),
        _ => message.to_string(),
    })
}

fn collapse_whitespace(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn sanitize_error_detail(value: &str) -> String {
    let detail = collapse_whitespace(value);
    let detail = redact_sensitive_pairs(&detail);
    truncate_error_detail(detail)
}

fn truncate_error_detail(value: String) -> String {
    let mut truncated = String::new();
    for (index, ch) in value.chars().enumerate() {
        if index >= MAX_UPSTREAM_ERROR_DETAIL_CHARS {
            truncated.push_str("...");
            return truncated;
        }
        truncated.push(ch);
    }
    truncated
}

fn decode_basic_xml_entities(value: &str) -> String {
    value
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

#[derive(Debug)]
struct SignedRequest {
    amz_date: String,
    payload_hash: String,
    authorization: String,
}

struct ManagementEndpoint {
    origin: url::Url,
    http_client: HttpClient,
}

/// RustFS admin/STS client.
pub struct RustfsAdminClient {
    base_url: String,
    access_key: String,
    secret_key: String,
    region: String,
    http_client: HttpClient,
    management: Option<ManagementEndpoint>,
}

fn default_http_client() -> HttpClient {
    HttpClient::builder()
        .connect_timeout(ADMIN_HTTP_CONNECT_TIMEOUT)
        .timeout(ADMIN_HTTP_REQUEST_TIMEOUT)
        .build()
        .unwrap_or_else(|_| HttpClient::new())
}

impl RustfsAdminClient {
    pub const STS_VERSION: &'static str = "2011-06-15";
    pub const STS_ACTION: &'static str = "AssumeRole";

    pub fn new_with_base_url(
        base_url: impl Into<String>,
        access_key: impl Into<String>,
        secret_key: impl Into<String>,
    ) -> Self {
        Self::new_with_base_url_and_http_client(
            base_url,
            access_key,
            secret_key,
            default_http_client(),
        )
    }

    pub fn new_with_base_url_and_ca_pem(
        base_url: impl Into<String>,
        access_key: impl Into<String>,
        secret_key: impl Into<String>,
        ca_pem: &[u8],
    ) -> Result<Self, RustfsClientError> {
        Self::new_with_base_url_tls_material(base_url, access_key, secret_key, Some(ca_pem), None)
    }

    pub fn new_with_base_url_tls_material(
        base_url: impl Into<String>,
        access_key: impl Into<String>,
        secret_key: impl Into<String>,
        ca_pem: Option<&[u8]>,
        client_cert_and_key: Option<(&[u8], &[u8])>,
    ) -> Result<Self, RustfsClientError> {
        let http_client =
            Self::build_http_client(HttpClient::builder(), ca_pem, client_cert_and_key)?;
        Ok(Self::new_with_base_url_and_http_client(
            base_url,
            access_key,
            secret_key,
            http_client,
        ))
    }

    /// Route Admin API requests to a dedicated HTTP(S) origin and connection pool.
    /// S3 and STS requests continue to use the original endpoint.
    ///
    /// # Errors
    /// Returns an error if the URL is not an HTTP(S) origin or the TLS material is invalid.
    pub fn with_management_endpoint(
        mut self,
        base_url: impl AsRef<str>,
        ca_pem: Option<&[u8]>,
        client_cert_and_key: Option<(&[u8], &[u8])>,
    ) -> Result<Self, RustfsClientError> {
        let origin = url::Url::parse(base_url.as_ref())
            .map_err(|_| RustfsClientError::RequestBuildFailed)?;
        if !matches!(origin.scheme(), "http" | "https")
            || origin.host().is_none()
            || origin.path() != "/"
            || !origin.username().is_empty()
            || origin.password().is_some()
            || origin.query().is_some()
            || origin.fragment().is_some()
        {
            return Err(RustfsClientError::RequestBuildFailed);
        }
        let http_client = Self::build_http_client(
            HttpClient::builder().redirect(reqwest::redirect::Policy::none()),
            ca_pem,
            client_cert_and_key,
        )?;
        self.management = Some(ManagementEndpoint {
            origin,
            http_client,
        });
        Ok(self)
    }

    fn build_http_client(
        builder: reqwest::ClientBuilder,
        ca_pem: Option<&[u8]>,
        client_cert_and_key: Option<(&[u8], &[u8])>,
    ) -> Result<HttpClient, RustfsClientError> {
        let mut builder = builder
            .connect_timeout(ADMIN_HTTP_CONNECT_TIMEOUT)
            .timeout(ADMIN_HTTP_REQUEST_TIMEOUT);
        if let Some(ca_pem) = ca_pem {
            let certs = Certificate::from_pem_bundle(ca_pem)
                .map_err(|_| RustfsClientError::InvalidTenantTlsCa)?;
            for cert in certs {
                builder = builder.add_root_certificate(cert);
            }
        }
        if let Some((cert_pem, key_pem)) = client_cert_and_key {
            let mut combined = Vec::with_capacity(cert_pem.len() + 1 + key_pem.len());
            combined.extend_from_slice(cert_pem);
            if !combined.ends_with(b"\n") {
                combined.push(b'\n');
            }
            combined.extend_from_slice(key_pem);
            let identity = Identity::from_pem(&combined)
                .map_err(|_| RustfsClientError::TlsClientBuildFailed)?;
            builder = builder.identity(identity);
        }
        builder
            .build()
            .map_err(|_| RustfsClientError::TlsClientBuildFailed)
    }

    pub fn new_with_base_url_and_http_client(
        base_url: impl Into<String>,
        access_key: impl Into<String>,
        secret_key: impl Into<String>,
        http_client: HttpClient,
    ) -> Self {
        Self {
            base_url: base_url.into(),
            access_key: access_key.into(),
            secret_key: secret_key.into(),
            region: "us-east-1".to_string(),
            http_client,
            management: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::helpers::{build_canonical_query, parse_tiers};
    use super::{RustfsTier, RustfsTierConfig};
    use std::collections::BTreeSet;

    fn parse_tier_names(body: &str) -> Result<BTreeSet<String>, RustfsClientError> {
        Ok(parse_tiers(body)?
            .into_iter()
            .map(|tier| tier.config.name)
            .collect())
    }
    use super::{RustfsClientError, StatusCode};

    #[test]
    fn tier_names_are_read_from_the_backend_object_and_secrets_are_ignored() {
        // Shape of GET /rustfs/admin/v3/tier from RustFS 1.0.2-preview.2 (credentials replaced).
        let body = r#"[
            {"type":"s3","s3":{"name":"COLD","endpoint":"https://s3.example.com","accessKey":"AK","secretKey":"SK","bucket":"cold","prefix":"hot/","region":"us-1","storageClass":""}},
            {"type":"rustfs","rustfs":{"name":"ARCHIVE","endpoint":"https://archive.example.com","accessKey":"AK","secretKey":"SK","bucket":"archive"}}
        ]"#;

        let names = parse_tier_names(body).expect("tier list parses");
        assert_eq!(
            names.into_iter().collect::<Vec<_>>(),
            vec!["ARCHIVE".to_string(), "COLD".to_string()]
        );
        assert!(parse_tier_names("[]").expect("empty list").is_empty());
        assert!(parse_tier_names("null").expect("null list").is_empty());
    }

    #[test]
    fn tier_settings_are_read_without_the_secret_key() {
        let body = r#"[
            {"type":"s3","s3":{"name":"COLD","endpoint":"https://gateway.example.com","accessKey":"AK","secretKey":"REDACTED","bucket":"cold","prefix":"rustfs/","region":"us-1","storageClass":""}},
            {"type":"minio","minio":{"name":"ARCHIVE","endpoint":"https://minio.example.com","accessKey":"AK2","secretKey":"REDACTED","bucket":"archive"}}
        ]"#;

        let tiers = parse_tiers(body).expect("tier list parses");
        assert_eq!(
            tiers,
            vec![
                RustfsTier {
                    config: RustfsTierConfig {
                        tier_type: "s3".to_string(),
                        name: "COLD".to_string(),
                        endpoint: "https://gateway.example.com".to_string(),
                        bucket: "cold".to_string(),
                        prefix: "rustfs/".to_string(),
                        region: "us-1".to_string(),
                    },
                    access_key: "AK".to_string(),
                },
                RustfsTier {
                    config: RustfsTierConfig {
                        tier_type: "minio".to_string(),
                        name: "ARCHIVE".to_string(),
                        endpoint: "https://minio.example.com".to_string(),
                        bucket: "archive".to_string(),
                        prefix: String::new(),
                        region: String::new(),
                    },
                    access_key: "AK2".to_string(),
                },
            ]
        );
        assert!(!format!("{tiers:?}").contains("REDACTED"));
    }

    #[test]
    fn tier_list_without_a_backend_name_is_rejected() {
        for body in [
            r#"{"type":"s3"}"#,
            r#"[{"s3":{"name":"COLD"}}]"#,
            r#"[{"type":"s3","s3":{}}]"#,
            r#"[{"type":"s3","s3":{"name":""}}]"#,
            r#"[{"type":"s3","minio":{"name":"COLD"}}]"#,
            "not json",
        ] {
            assert!(
                matches!(
                    parse_tier_names(body),
                    Err(RustfsClientError::ParseResponseFailed)
                ),
                "{body} must be rejected"
            );
        }
    }

    #[test]
    fn canonical_query_uses_sigv4_uri_encoding_and_encoded_sort_order() {
        let query = build_canonical_query(&[
            ("z", "a b~c/雪"),
            ("a~", "second"),
            ("a ", "first"),
            ("amp", "&="),
            ("dup", "z"),
            ("dup", "a"),
            ("empty", ""),
            ("雪", "key"),
        ]);

        assert_eq!(
            query,
            "%E9%9B%AA=key&a%20=first&amp=%26%3D&a~=second&dup=a&dup=z&empty=&z=a%20b~c%2F%E9%9B%AA"
        );
    }

    /// Regression test for the redaction step dropped during the rustfs-admin
    /// extraction: an upstream error body containing credential-shaped
    /// fields must never reach `Display`/gRPC status in cleartext.
    #[test]
    fn unexpected_status_redacts_sensitive_upstream_error_summary_end_to_end() {
        let body = r#"{"code":"InvalidRequest","message":"secretkey: SK_TEST clientSecret: oidc-secret SecretAccessKey: SK_STS AccessKeyId: AKIA_STS <SecretAccessKey>SK_XML</SecretAccessKey> <AccessKeyId>AKIA_XML</AccessKeyId>"}"#;
        let err = RustfsClientError::unexpected_status_with_limited_body(
            StatusCode::BAD_REQUEST,
            body,
            false,
        );

        let message = err.to_string();
        assert!(message.contains("secretkey: <redacted>"));
        assert!(message.contains("clientSecret: <redacted>"));
        assert!(message.contains("SecretAccessKey: <redacted>"));
        assert!(message.contains("AccessKeyId: <redacted>"));
        assert!(message.contains("<SecretAccessKey><redacted></SecretAccessKey>"));
        assert!(message.contains("<AccessKeyId><redacted></AccessKeyId>"));
        assert!(!message.contains("SK_TEST"));
        assert!(!message.contains("oidc-secret"));
        assert!(!message.contains("SK_STS"));
        assert!(!message.contains("AKIA_STS"));
        assert!(!message.contains("SK_XML"));
        assert!(!message.contains("AKIA_XML"));
    }
}
