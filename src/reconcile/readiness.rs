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

use super::statefulset_owned_by_tenant;
use crate::context::{Context, Error};
use crate::types;
use crate::types::v1alpha1::tenant::{Tenant, pod_annotation_owners};
use crate::types::v1alpha1::tls::TLS_HASH_ANNOTATION;
use k8s_openapi::api::apps::v1::StatefulSet;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::StatusCause;
use kube::api::{Patch, PatchParams};
use kube::{Api, ResourceExt};
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// Apply the desired workload with UID and resourceVersion preconditions.
pub(super) async fn apply_statefulset(
    ctx: &Context,
    tenant: &Tenant,
    namespace: &str,
    existing: &StatefulSet,
    mut desired: StatefulSet,
) -> Result<StatefulSet, Error> {
    if !statefulset_owned_by_tenant(existing, tenant) {
        return Err(types::error::Error::InternalError {
            msg: format!(
                "StatefulSet '{}' is not owned by Tenant '{}'",
                existing.name_any(),
                tenant.name()
            ),
        }
        .into());
    }
    let uid = existing
        .metadata
        .uid
        .as_ref()
        .ok_or_else(|| types::error::Error::InternalError {
            msg: format!("StatefulSet '{}' has no UID", existing.name_any()),
        })?;
    let resource_version = existing.metadata.resource_version.as_ref().ok_or_else(|| {
        types::error::Error::InternalError {
            msg: format!(
                "StatefulSet '{}' has no resourceVersion",
                existing.name_any()
            ),
        }
    })?;
    desired.metadata.uid = Some(uid.clone());
    desired.metadata.resource_version = Some(resource_version.clone());

    let removals = retain_shared_annotations_until_removal(existing, tenant, &mut desired);
    let params = PatchParams::apply("rustfs-operator");
    let updated = match ctx.apply_statefulset(&desired, namespace, &params).await {
        Ok(updated) => updated,
        Err(error) if reclaimable_conflicts(&error.causes, tenant) => {
            // The rejected apply persisted nothing. Reuse its complete template
            // and preconditions so concurrent changes cannot broaden ownership.
            ctx.apply_statefulset(&desired, namespace, &params.force())
                .await
                .map_err(|error| Error::Kube {
                    source: *error.source,
                })?
        }
        Err(error) => {
            return Err(Error::Kube {
                source: *error.source,
            });
        }
    };

    if removals.is_empty() {
        return Ok(updated);
    }
    let resource_version =
        updated
            .resource_version()
            .ok_or_else(|| types::error::Error::InternalError {
                msg: format!(
                    "Applied StatefulSet '{}' has no resourceVersion",
                    updated.name_any()
                ),
            })?;
    let patch = json!({
        "metadata": {"uid": uid, "resourceVersion": resource_version},
        "spec": {"template": {"metadata": {"annotations": removals}}}
    });
    Api::<StatefulSet>::namespaced(ctx.client.clone(), namespace)
        .patch(
            &updated.name_any(),
            &PatchParams::default(),
            &Patch::Merge(patch),
        )
        .await
        .map_err(|source| Error::Kube { source })
}

fn retain_shared_annotations_until_removal<'a>(
    existing: &'a StatefulSet,
    tenant: &Tenant,
    desired: &mut StatefulSet,
) -> BTreeMap<&'a str, Value> {
    let (Some(live), Some(template)) = (
        existing
            .spec
            .as_ref()
            .and_then(|s| s.template.metadata.as_ref())
            .and_then(|m| m.annotations.as_ref()),
        desired
            .spec
            .as_mut()
            .and_then(|s| s.template.metadata.as_mut()),
    ) else {
        return BTreeMap::new();
    };
    let (owned, external) = pod_annotation_owners(existing);
    let declared = tenant.spec.pod_annotations.as_ref();
    let mut removals = BTreeMap::new();
    for key in owned.intersection(&external).copied() {
        if key == TLS_HASH_ANNOTATION
            || declared.is_some_and(|annotations| annotations.contains_key(key))
        {
            continue;
        }
        if let Some(value) = live.get(key) {
            // SSA omission relinquishes a shared key. Keep our ownership until the
            // guarded deletion succeeds so a retry can still identify the key.
            template
                .annotations
                .get_or_insert_default()
                .insert(key.to_owned(), value.clone());
            removals.insert(key, Value::Null);
        }
    }

    removals
}

fn reclaimable_conflicts(causes: &[StatusCause], tenant: &Tenant) -> bool {
    !causes.is_empty() && causes.iter().all(|cause| {
        let Some(field) = cause.field.as_deref() else {
            return false;
        };
        if cause.reason.as_deref() != Some("FieldManagerConflict") {
            return false;
        }
        if let Some(key) = field.strip_prefix(".spec.template.metadata.annotations.") {
            return key != TLS_HASH_ANNOTATION
                && tenant
                    .spec
                    .pod_annotations
                    .as_ref()
                    .is_some_and(|declared| declared.contains_key(key));
        }
        matches!(
            field,
            ".spec.template.spec.containers[name=\"rustfs\"].readinessProbe.initialDelaySeconds"
                | ".spec.template.spec.containers[name=\"rustfs\"].readinessProbe.timeoutSeconds"
                | ".spec.template.spec.containers[name=\"rustfs\"].readinessProbe.periodSeconds"
                | ".spec.template.spec.containers[name=\"rustfs\"].readinessProbe.failureThreshold"
                | ".spec.template.spec.containers[name=\"rustfs\"].readinessProbe.successThreshold"
        )
    })
}

#[cfg(test)]
#[path = "readiness_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "readiness_rollout_tests.rs"]
mod rollout_tests;
