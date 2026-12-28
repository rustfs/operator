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

use kube::api::ListParams;
use kube::core::{ApiResource, DynamicObject, GroupVersionKind};
use kube::{Api, Client};
use tonic::Status;

use crate::grant::state_namespace;
use crate::ownership::{ClaimState, OwnershipStore};
use crate::parameters::{BackendParameters, DRIVER_NAME, backend_id};

fn resource(kind: &str, plural: &str) -> ApiResource {
    ApiResource::from_gvk_with_plural(
        &GroupVersionKind::gvk("objectstorage.k8s.io", "v1alpha1", kind),
        plural,
    )
}

fn field<'a>(object: &'a DynamicObject, pointer: &str) -> Option<&'a str> {
    object
        .data
        .pointer(pointer)
        .and_then(|value| value.as_str())
}

fn lookup_error(error: kube::Error) -> Status {
    Status::internal(format!("COSI revoke resource lookup failed: {error}"))
}

/// Sidecar v0.2.2 sends only bucket and account IDs during revocation.
/// Recover the backend from the deleting COSI object and verify its original claim.
pub async fn resolve_backend(
    kube: &Client,
    bucket_id: &str,
    account_id: &str,
) -> Result<BackendParameters, Box<Status>> {
    let accesses =
        Api::<DynamicObject>::all_with(kube.clone(), &resource("BucketAccess", "bucketaccesses"));
    let buckets = Api::<DynamicObject>::all_with(kube.clone(), &resource("Bucket", "buckets"));
    let classes = Api::<DynamicObject>::all_with(
        kube.clone(),
        &resource("BucketAccessClass", "bucketaccessclasses"),
    );
    let mut list = ListParams::default().limit(100);
    let mut matched = None;
    loop {
        let page = accesses.list(&list).await.map_err(lookup_error)?;
        for access in page.items {
            if access.metadata.deletion_timestamp.is_none()
                || field(&access, "/status/accountID") != Some(account_id)
            {
                continue;
            }
            let (Some(namespace), Some(claim_name)) = (
                access.metadata.namespace.as_deref(),
                field(&access, "/spec/bucketClaimName"),
            ) else {
                continue;
            };
            let claims = Api::<DynamicObject>::namespaced_with(
                kube.clone(),
                namespace,
                &resource("BucketClaim", "bucketclaims"),
            );
            let Some(claim) = claims.get_opt(claim_name).await.map_err(lookup_error)? else {
                continue;
            };
            let Some(bucket_name) = field(&claim, "/status/bucketName") else {
                continue;
            };
            let Some(bucket) = buckets.get_opt(bucket_name).await.map_err(lookup_error)? else {
                continue;
            };
            if field(&bucket, "/status/bucketID") != Some(bucket_id)
                || !field(&bucket, "/spec/driverName")
                    .is_some_and(|driver| driver.eq_ignore_ascii_case(DRIVER_NAME))
            {
                continue;
            }
            if matched.replace(access).is_some() {
                return Err(Status::failed_precondition("ambiguous COSI revocation target").into());
            }
        }
        let Some(next) = page.metadata.continue_.filter(|token| !token.is_empty()) else {
            break;
        };
        list = list.continue_token(&next);
    }

    let access = matched
        .ok_or_else(|| Status::failed_precondition("deleting COSI access could not be resolved"))?;
    let uid = access
        .metadata
        .uid
        .as_deref()
        .ok_or_else(|| Status::failed_precondition("COSI BucketAccess is missing its UID"))?;
    let class_name = field(&access, "/spec/bucketAccessClassName")
        .ok_or_else(|| Status::failed_precondition("COSI BucketAccess is missing its class"))?;
    let class = classes.get(class_name).await.map_err(lookup_error)?;
    if !field(&class, "/driverName").is_some_and(|driver| driver.eq_ignore_ascii_case(DRIVER_NAME))
    {
        return Err(
            Status::failed_precondition("COSI access class belongs to a different driver").into(),
        );
    }
    let values = serde_json::from_value(class.data.get("parameters").cloned().unwrap_or_default())
        .map_err(|_| Status::failed_precondition("COSI access class has invalid parameters"))?;
    let params = BackendParameters::from_map(&values)
        .map_err(|error| Status::failed_precondition(error.to_string()))?;
    let backend = backend_id(&params);
    let grant_name = format!("ba-{uid}");
    let store = OwnershipStore::new(kube.clone(), state_namespace(kube));
    let claim = store
        .get_account_claim(&backend, account_id)
        .await
        .map_err(|error| Status::internal(error.to_string()))?;
    if !claim.is_some_and(|claim| {
        claim.grant_name == grant_name
            && claim.backend_id == backend
            && claim.account_id == account_id
            && matches!(
                claim.state,
                ClaimState::Ready | ClaimState::Revoking | ClaimState::Revoked
            )
    }) {
        return Err(Status::failed_precondition(
            "COSI revocation target does not match the recorded owner",
        )
        .into());
    }
    Ok(params)
}
