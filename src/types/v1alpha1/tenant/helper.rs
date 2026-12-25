//  Copyright 2025 RustFS Team
//
//  Licensed under the Apache License, Version 2.0 (the "License");
//  you may not use this file except in compliance with the License.
//  You may obtain a copy of the License at
//
//      http:www.apache.org/licenses/LICENSE-2.0
//
//  Unless required by applicable law or agreed to in writing, software
//  distributed under the License is distributed on an "AS IS" BASIS,
//  WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
//  See the License for the specific language governing permissions and
//  limitations under the License.

/// Default RustFS container image when neither spec.image nor TENANT_RUSTFS_IMAGE is set.
pub const DEFAULT_RUSTFS_IMAGE: &str = "rustfs/rustfs:1.0.0";

pub(crate) fn get_rustfs_image() -> Option<String> {
    std::env::var("TENANT_RUSTFS_IMAGE").ok()
}

/// Returns the RustFS image to use: spec image > TENANT_RUSTFS_IMAGE env > default.
/// Never returns empty; StatefulSet container.image is required by Kubernetes.
pub(crate) fn get_rustfs_image_or_default(explicit: Option<&String>) -> String {
    explicit
        .cloned()
        .or_else(get_rustfs_image)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_RUSTFS_IMAGE.to_string())
}

pub(crate) fn get_rustfs_mount_path() -> Option<String> {
    Some("/data".to_owned())
}

/// Selects the mTLS readiness probe mode (`curl`, `rustfs-strict`, `rustfs`, or `tcp`).
/// Defaults to `curl`, which probes the local data listener using the headless Service's TLS name.
/// Set `rustfs-strict` for images whose built-in `rustfs health` supports `--server-name`.
/// Set `rustfs` on the operator process or in `tenant.spec.env` to run the built-in
/// `rustfs health --ready --insecure --timeout 2` subcommand on RustFS images that include it
/// (both standard and distroless images without `curl`).
/// Set `tcp` / `tcpSocket` for older distroless images that lack both `curl` and `rustfs health`
/// (caveat: `tcpSocket` succeeds as soon as port 9000 accepts TCP connections, before
/// `/health/ready` confirms storage read quorum).
pub const TENANT_MTLS_READINESS_PROBE_ENV: &str = "TENANT_MTLS_READINESS_PROBE";
pub const RUSTFS_MTLS_READINESS_PROBE_ENV: &str = "RUSTFS_MTLS_READINESS_PROBE";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum MtlsReadinessProbeMode {
    #[default]
    Curl,
    Rustfs,
    RustfsStrict,
    Tcp,
}

impl MtlsReadinessProbeMode {
    pub(crate) fn parse(value: &str) -> Option<Self> {
        let trimmed = value.trim();
        if trimmed.eq_ignore_ascii_case("rustfs") {
            Some(Self::Rustfs)
        } else if trimmed.eq_ignore_ascii_case("rustfs-strict") {
            Some(Self::RustfsStrict)
        } else if trimmed.eq_ignore_ascii_case("curl") || trimmed.eq_ignore_ascii_case("exec") {
            Some(Self::Curl)
        } else if trimmed.eq_ignore_ascii_case("tcp") || trimmed.eq_ignore_ascii_case("tcpsocket") {
            Some(Self::Tcp)
        } else {
            None
        }
    }
}

fn parse_tenant_env_mode(
    explicit_env: &[k8s_openapi::api::core::v1::EnvVar],
    env_name: &str,
) -> Option<MtlsReadinessProbeMode> {
    for env in explicit_env.iter().rev().filter(|env| env.name == env_name) {
        let Some(raw_value) = env.value.as_deref() else {
            tracing::warn!(
                env = env_name,
                has_value_from = env.value_from.is_some(),
                "Ignoring tenant env mTLS readiness probe override without a literal value; valueFrom is not supported for probe mode selection"
            );
            continue;
        };
        if raw_value.trim().is_empty() {
            tracing::warn!(
                env = env_name,
                "Ignoring empty tenant env mTLS readiness probe override; expected one of: curl, exec, rustfs-strict, rustfs, tcp, tcpSocket"
            );
            continue;
        }
        if let Some(mode) = MtlsReadinessProbeMode::parse(raw_value) {
            return Some(mode);
        }
        tracing::warn!(
            env = env_name,
            value = raw_value,
            "Ignoring unrecognized tenant env mTLS readiness probe override; expected one of: curl, exec, rustfs-strict, rustfs, tcp, tcpSocket"
        );
    }
    None
}

fn parse_operator_env_mode<F>(
    get_operator_env: &F,
    env_name: &str,
) -> Option<MtlsReadinessProbeMode>
where
    F: Fn(&str) -> Option<String>,
{
    let raw_value = get_operator_env(env_name)?;
    if raw_value.trim().is_empty() {
        tracing::warn!(
            env = env_name,
            "Ignoring empty operator env mTLS readiness probe setting; expected one of: curl, exec, rustfs-strict, rustfs, tcp, tcpSocket"
        );
        return None;
    }
    if let Some(mode) = MtlsReadinessProbeMode::parse(&raw_value) {
        return Some(mode);
    }
    tracing::warn!(
        env = env_name,
        value = raw_value,
        "Ignoring unrecognized operator env mTLS readiness probe setting; expected one of: curl, exec, rustfs-strict, rustfs, tcp, tcpSocket"
    );
    None
}

fn resolve_mtls_readiness_probe_mode<F>(
    explicit_env: &[k8s_openapi::api::core::v1::EnvVar],
    get_operator_env: F,
) -> MtlsReadinessProbeMode
where
    F: Fn(&str) -> Option<String>,
{
    parse_tenant_env_mode(explicit_env, TENANT_MTLS_READINESS_PROBE_ENV)
        .or_else(|| parse_tenant_env_mode(explicit_env, RUSTFS_MTLS_READINESS_PROBE_ENV))
        .or_else(|| parse_operator_env_mode(&get_operator_env, TENANT_MTLS_READINESS_PROBE_ENV))
        .or_else(|| parse_operator_env_mode(&get_operator_env, RUSTFS_MTLS_READINESS_PROBE_ENV))
        .unwrap_or_default()
}

pub(crate) fn mtls_readiness_probe_mode(
    explicit_env: &[k8s_openapi::api::core::v1::EnvVar],
) -> MtlsReadinessProbeMode {
    resolve_mtls_readiness_probe_mode(explicit_env, |name| std::env::var(name).ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use k8s_openapi::api::core::v1::{ConfigMapKeySelector, EnvVar, EnvVarSource};

    fn env_literal(name: &str, value: &str) -> EnvVar {
        EnvVar {
            name: name.to_string(),
            value: Some(value.to_string()),
            ..Default::default()
        }
    }

    fn env_value_from(name: &str) -> EnvVar {
        EnvVar {
            name: name.to_string(),
            value: None,
            value_from: Some(EnvVarSource {
                config_map_key_ref: Some(ConfigMapKeySelector {
                    name: "probe-config".to_string(),
                    key: "mode".to_string(),
                    optional: None,
                }),
                ..Default::default()
            }),
        }
    }

    fn no_operator_env(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn parse_recognizes_explicit_modes_and_rejects_invalid_values() {
        assert_eq!(
            MtlsReadinessProbeMode::parse("curl"),
            Some(MtlsReadinessProbeMode::Curl)
        );
        assert_eq!(
            MtlsReadinessProbeMode::parse("  CURL  "),
            Some(MtlsReadinessProbeMode::Curl)
        );
        assert_eq!(
            MtlsReadinessProbeMode::parse("exec"),
            Some(MtlsReadinessProbeMode::Curl)
        );
        assert_eq!(
            MtlsReadinessProbeMode::parse("EXEC"),
            Some(MtlsReadinessProbeMode::Curl)
        );
        assert_eq!(
            MtlsReadinessProbeMode::parse("rustfs"),
            Some(MtlsReadinessProbeMode::Rustfs)
        );
        assert_eq!(
            MtlsReadinessProbeMode::parse("  RustFS "),
            Some(MtlsReadinessProbeMode::Rustfs)
        );
        assert_eq!(
            MtlsReadinessProbeMode::parse("  RustFS-Strict "),
            Some(MtlsReadinessProbeMode::RustfsStrict)
        );
        assert_eq!(
            MtlsReadinessProbeMode::parse("tcp"),
            Some(MtlsReadinessProbeMode::Tcp)
        );
        assert_eq!(
            MtlsReadinessProbeMode::parse("tcpSocket"),
            Some(MtlsReadinessProbeMode::Tcp)
        );
        assert_eq!(
            MtlsReadinessProbeMode::parse(" TCPSOCKET "),
            Some(MtlsReadinessProbeMode::Tcp)
        );

        assert_eq!(MtlsReadinessProbeMode::parse(""), None);
        assert_eq!(MtlsReadinessProbeMode::parse("   "), None);
        assert_eq!(MtlsReadinessProbeMode::parse("tpc"), None);
        assert_eq!(MtlsReadinessProbeMode::parse("http"), None);
    }

    #[test]
    fn defaults_to_curl_when_unset() {
        assert_eq!(
            resolve_mtls_readiness_probe_mode(&[], no_operator_env),
            MtlsReadinessProbeMode::Curl
        );
    }

    #[test]
    fn tenant_env_supports_all_modes_and_overrides_operator_env() {
        let operator_tcp =
            |name: &str| (name == TENANT_MTLS_READINESS_PROBE_ENV).then(|| "tcp".to_string());

        for (raw, expected) in [
            ("curl", MtlsReadinessProbeMode::Curl),
            ("exec", MtlsReadinessProbeMode::Curl),
            ("rustfs", MtlsReadinessProbeMode::Rustfs),
            ("rustfs-strict", MtlsReadinessProbeMode::RustfsStrict),
            ("tcp", MtlsReadinessProbeMode::Tcp),
            ("tcpSocket", MtlsReadinessProbeMode::Tcp),
        ] {
            let env = vec![env_literal(TENANT_MTLS_READINESS_PROBE_ENV, raw)];
            assert_eq!(
                resolve_mtls_readiness_probe_mode(&env, operator_tcp),
                expected,
                "mode `{raw}` should resolve to {expected:?}"
            );
        }

        let alias_env = vec![env_literal(RUSTFS_MTLS_READINESS_PROBE_ENV, "rustfs")];
        assert_eq!(
            resolve_mtls_readiness_probe_mode(&alias_env, operator_tcp),
            MtlsReadinessProbeMode::Rustfs
        );
    }

    #[test]
    fn tenant_env_alias_precedence_prefers_tenant_var_over_rustfs_var() {
        let tenant_first = vec![
            env_literal(TENANT_MTLS_READINESS_PROBE_ENV, "rustfs"),
            env_literal(RUSTFS_MTLS_READINESS_PROBE_ENV, "tcp"),
        ];
        assert_eq!(
            resolve_mtls_readiness_probe_mode(&tenant_first, no_operator_env),
            MtlsReadinessProbeMode::Rustfs
        );

        let rustfs_first = vec![
            env_literal(RUSTFS_MTLS_READINESS_PROBE_ENV, "tcp"),
            env_literal(TENANT_MTLS_READINESS_PROBE_ENV, "rustfs"),
        ];
        assert_eq!(
            resolve_mtls_readiness_probe_mode(&rustfs_first, no_operator_env),
            MtlsReadinessProbeMode::Rustfs
        );

        let duplicate_same_name = vec![
            env_literal(TENANT_MTLS_READINESS_PROBE_ENV, "tcp"),
            env_literal(TENANT_MTLS_READINESS_PROBE_ENV, "rustfs"),
        ];
        assert_eq!(
            resolve_mtls_readiness_probe_mode(&duplicate_same_name, no_operator_env),
            MtlsReadinessProbeMode::Rustfs
        );
    }

    #[test]
    fn operator_env_fallback_and_alias_precedence() {
        let both_operator_vars = |name: &str| match name {
            TENANT_MTLS_READINESS_PROBE_ENV => Some("rustfs".to_string()),
            RUSTFS_MTLS_READINESS_PROBE_ENV => Some("tcp".to_string()),
            _ => None,
        };
        assert_eq!(
            resolve_mtls_readiness_probe_mode(&[], both_operator_vars),
            MtlsReadinessProbeMode::Rustfs
        );

        let only_rustfs_operator_var =
            |name: &str| (name == RUSTFS_MTLS_READINESS_PROBE_ENV).then(|| "tcpSocket".to_string());
        assert_eq!(
            resolve_mtls_readiness_probe_mode(&[], only_rustfs_operator_var),
            MtlsReadinessProbeMode::Tcp
        );

        let invalid_primary_valid_alias = |name: &str| match name {
            TENANT_MTLS_READINESS_PROBE_ENV => Some("bogus".to_string()),
            RUSTFS_MTLS_READINESS_PROBE_ENV => Some("rustfs".to_string()),
            _ => None,
        };
        assert_eq!(
            resolve_mtls_readiness_probe_mode(&[], invalid_primary_valid_alias),
            MtlsReadinessProbeMode::Rustfs
        );

        let empty_primary_invalid_alias = |name: &str| match name {
            TENANT_MTLS_READINESS_PROBE_ENV => Some("   ".to_string()),
            RUSTFS_MTLS_READINESS_PROBE_ENV => Some("unknown".to_string()),
            _ => None,
        };
        assert_eq!(
            resolve_mtls_readiness_probe_mode(&[], empty_primary_invalid_alias),
            MtlsReadinessProbeMode::Curl
        );
    }

    #[test]
    fn invalid_empty_and_value_from_tenant_env_do_not_clobber_operator_env() {
        let operator_rustfs =
            |name: &str| (name == TENANT_MTLS_READINESS_PROBE_ENV).then(|| "rustfs".to_string());

        let cases = [
            vec![env_literal(TENANT_MTLS_READINESS_PROBE_ENV, "")],
            vec![env_literal(TENANT_MTLS_READINESS_PROBE_ENV, "   ")],
            vec![env_literal(TENANT_MTLS_READINESS_PROBE_ENV, "typo")],
            vec![env_value_from(TENANT_MTLS_READINESS_PROBE_ENV)],
            vec![EnvVar {
                name: TENANT_MTLS_READINESS_PROBE_ENV.to_string(),
                value: None,
                value_from: None,
            }],
            vec![env_value_from(RUSTFS_MTLS_READINESS_PROBE_ENV)],
        ];

        for env in &cases {
            assert_eq!(
                resolve_mtls_readiness_probe_mode(env, operator_rustfs),
                MtlsReadinessProbeMode::Rustfs,
                "unusable tenant env {env:?} must fall back to operator env"
            );
            assert_eq!(
                resolve_mtls_readiness_probe_mode(env, no_operator_env),
                MtlsReadinessProbeMode::Curl,
                "unusable tenant env {env:?} must fall back to default Curl when operator env is unset"
            );
        }

        let invalid_primary_falls_back_to_valid_tenant_alias = vec![
            env_value_from(TENANT_MTLS_READINESS_PROBE_ENV),
            env_literal(RUSTFS_MTLS_READINESS_PROBE_ENV, "tcp"),
        ];
        assert_eq!(
            resolve_mtls_readiness_probe_mode(
                &invalid_primary_falls_back_to_valid_tenant_alias,
                operator_rustfs,
            ),
            MtlsReadinessProbeMode::Tcp
        );

        let trailing_empty_does_not_clobber_earlier_valid_tenant_entry = vec![
            env_literal(TENANT_MTLS_READINESS_PROBE_ENV, "tcp"),
            env_literal(TENANT_MTLS_READINESS_PROBE_ENV, ""),
        ];
        assert_eq!(
            resolve_mtls_readiness_probe_mode(
                &trailing_empty_does_not_clobber_earlier_valid_tenant_entry,
                operator_rustfs,
            ),
            MtlsReadinessProbeMode::Tcp
        );
    }
}
