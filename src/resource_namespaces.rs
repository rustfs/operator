// Copyright 2026 RustFS Team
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

use snafu::Snafu;

pub(crate) const OPERATOR_DISCOVERY_RESOURCE_NAMESPACES_ENV: &str =
    "OPERATOR_DISCOVERY_RESOURCE_NAMESPACES";
const MAX_NAMESPACE_LENGTH: usize = 63;

#[derive(Debug, Snafu)]
pub(crate) enum ResourceNamespacesError {
    #[snafu(display("{OPERATOR_DISCOVERY_RESOURCE_NAMESPACES_ENV} contains non-UTF-8 data"))]
    NonUtf8,

    #[snafu(display(
        "invalid namespace {value:?} in {OPERATOR_DISCOVERY_RESOURCE_NAMESPACES_ENV}; expected a DNS-1123 label"
    ))]
    InvalidNamespace { value: String },
}

/// Namespaces whose Secret and ConfigMap metadata the operator watches and reads.
///
/// `None` preserves the default cluster-wide metadata watches. `Some` restricts
/// discovery to the listed namespaces.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct ResourceNamespaces(Option<Vec<String>>);

impl ResourceNamespaces {
    pub(crate) fn from_env() -> Result<Self, ResourceNamespacesError> {
        match std::env::var(OPERATOR_DISCOVERY_RESOURCE_NAMESPACES_ENV) {
            Ok(value) => Self::parse(&value),
            Err(std::env::VarError::NotPresent) => Ok(Self::default()),
            Err(std::env::VarError::NotUnicode(_)) => Err(ResourceNamespacesError::NonUtf8),
        }
    }

    pub(crate) fn parse(value: &str) -> Result<Self, ResourceNamespacesError> {
        let value = value.trim();
        if value.is_empty() {
            return Ok(Self::default());
        }

        let mut namespaces = Vec::new();
        for raw in value.split(',') {
            let namespace = raw.trim();
            if !valid_namespace(namespace) {
                return Err(ResourceNamespacesError::InvalidNamespace {
                    value: namespace.to_string(),
                });
            }
            if !namespaces.iter().any(|existing| existing == namespace) {
                namespaces.push(namespace.to_string());
            }
        }
        Ok(Self(Some(namespaces)))
    }

    pub(crate) fn selected(&self) -> Option<&[String]> {
        self.0.as_deref()
    }

    pub(crate) fn is_restricted(&self) -> bool {
        self.0.is_some()
    }

    pub(crate) fn allows(&self, namespace: &str) -> bool {
        self.0
            .as_ref()
            .is_none_or(|namespaces| namespaces.iter().any(|allowed| allowed == namespace))
    }
}

fn valid_namespace(namespace: &str) -> bool {
    !namespace.is_empty()
        && namespace.len() <= MAX_NAMESPACE_LENGTH
        && namespace
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        && namespace
            .as_bytes()
            .first()
            .is_some_and(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        && namespace
            .as_bytes()
            .last()
            .is_some_and(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_configuration_keeps_cluster_wide_discovery() {
        assert_eq!(
            ResourceNamespaces::parse("").unwrap(),
            ResourceNamespaces::default()
        );
        assert_eq!(
            ResourceNamespaces::parse("   ").unwrap(),
            ResourceNamespaces::default()
        );
        let namespaces = ResourceNamespaces::default();
        assert!(!namespaces.is_restricted());
        assert!(namespaces.selected().is_none());
        assert!(namespaces.allows("any-namespace"));
    }

    #[test]
    fn parse_trims_deduplicates_and_preserves_order() {
        let namespaces =
            ResourceNamespaces::parse(" rustfs-system,rustfs-tenants,rustfs-system ").unwrap();
        assert_eq!(
            namespaces.selected(),
            Some(&["rustfs-system".to_string(), "rustfs-tenants".to_string()][..])
        );
        assert!(namespaces.is_restricted());
        assert!(namespaces.allows("rustfs-system"));
        assert!(namespaces.allows("rustfs-tenants"));
        assert!(!namespaces.allows("default"));
    }

    #[test]
    fn parse_rejects_invalid_namespace_labels() {
        for value in [
            "rustfs_system",
            "RustFS",
            "-rustfs",
            "rustfs-",
            "rustfs,",
            ",rustfs",
            "rustfs,,tenants",
            "a.b",
        ] {
            assert!(
                matches!(
                    ResourceNamespaces::parse(value),
                    Err(ResourceNamespacesError::InvalidNamespace { .. })
                ),
                "{value:?} must be rejected"
            );
        }
        let too_long = "a".repeat(64);
        assert!(matches!(
            ResourceNamespaces::parse(&too_long),
            Err(ResourceNamespacesError::InvalidNamespace { .. })
        ));
    }
}
