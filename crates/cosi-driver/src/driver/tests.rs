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

use std::convert::Infallible;
use std::sync::Mutex;

use axum::Router;
use http::{HeaderMap, Method, StatusCode, Uri, header};
use http_body_util::BodyExt;
use kube::client::Body as KubeBody;
use serde_json::{Value, json};
use tokio::sync::mpsc::{self, UnboundedReceiver};

use super::*;

fn kube_fixture(access_params: &HashMap<String, String>) -> Client {
    let objects = Arc::new(Mutex::new(HashMap::from([(
        "/api/v1/namespaces/cosi-system/secrets/backend-credentials".to_string(),
        json!({
            "apiVersion": "v1",
            "kind": "Secret",
            "metadata": {"name": "backend-credentials"},
            "data": {"accesskey": "Zml4dHVyZS1hY2Nlc3M=", "secretkey": "Zml4dHVyZS1zZWNyZXQ="},
        }),
    )])));
    const COSI: &str = "/apis/objectstorage.k8s.io/v1alpha1";
    objects.lock().unwrap().extend([
        (format!("{COSI}/bucketaccesses"), json!({
            "apiVersion": "objectstorage.k8s.io/v1alpha1", "kind": "BucketAccessList",
            "metadata": {},
            "items": [{
                "apiVersion": "objectstorage.k8s.io/v1alpha1", "kind": "BucketAccess",
                "metadata": {"name": "legacy-access", "namespace": "cosi-system", "uid": "legacy", "deletionTimestamp": "2026-01-01T00:00:00Z"},
                "spec": {"bucketClaimName": "legacy-claim", "bucketAccessClassName": "legacy-class"},
                "status": {"accountID": "ba-legacy"},
            }],
        })),
        (format!("{COSI}/namespaces/cosi-system/bucketclaims/legacy-claim"), json!({
            "apiVersion": "objectstorage.k8s.io/v1alpha1", "kind": "BucketClaim",
            "metadata": {"name": "legacy-claim", "namespace": "cosi-system"},
            "status": {"bucketName": "legacy-bucket"},
        })),
        (format!("{COSI}/buckets/legacy-bucket"), json!({
            "apiVersion": "objectstorage.k8s.io/v1alpha1", "kind": "Bucket",
            "metadata": {"name": "legacy-bucket"},
            "spec": {"driverName": DRIVER_NAME},
            "status": {"bucketID": "cosi-bucket"},
        })),
        (format!("{COSI}/bucketaccessclasses/legacy-class"), json!({
            "apiVersion": "objectstorage.k8s.io/v1alpha1", "kind": "BucketAccessClass",
            "metadata": {"name": "legacy-class"},
            "driverName": DRIVER_NAME, "parameters": access_params,
        })),
    ]);
    let versions = std::sync::atomic::AtomicU64::new(1);
    let service = tower::service_fn(move |request: http::Request<KubeBody>| {
        let version = versions.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let objects = objects.clone();
        async move {
            let (parts, body) = request.into_parts();
            let path = parts.uri.path();
            let value = if matches!(parts.method, Method::POST | Method::PUT) {
                let mut value: Value =
                    serde_json::from_slice(&body.collect().await.unwrap().to_bytes()).unwrap();
                value["metadata"]["resourceVersion"] = json!(version.to_string());
                let key = if parts.method == Method::POST {
                    format!("{path}/{}", value["metadata"]["name"].as_str().unwrap())
                } else {
                    path.to_string()
                };
                objects.lock().unwrap().insert(key, value.clone());
                Some(value)
            } else if parts.method == Method::GET {
                objects.lock().unwrap().get(path).cloned()
            } else {
                assert_eq!(parts.method, Method::DELETE);
                objects.lock().unwrap().remove(path).map(|_| {
                    json!({
                        "apiVersion": "v1", "kind": "Status", "status": "Success",
                    })
                })
            };
            let (status, response) = value.map_or_else(
                || (404, json!({"apiVersion": "v1", "kind": "Status", "status": "Failure", "reason": "NotFound", "code": 404})),
                |value| (200, value),
            );
            Ok::<_, Infallible>(
                http::Response::builder()
                    .status(status)
                    .body(KubeBody::from(serde_json::to_vec(&response).unwrap()))
                    .unwrap(),
            )
        }
    });
    Client::new(service, "cosi-system")
}

type Calls = UnboundedReceiver<(Method, String)>;

async fn listener_fixture(management: bool) -> (String, Calls, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let host = listener.local_addr().unwrap().to_string();
    let expected_host = host.clone();
    let (sender, receiver) = mpsc::unbounded_channel();
    let users = Arc::new(Mutex::new(HashMap::<String, Value>::new()));
    let policies = Arc::new(Mutex::new(HashMap::<String, Value>::new()));
    let router = Router::new().fallback(move |method: Method, uri: Uri, headers: HeaderMap, body:axum::body::Bytes| {
        let users=users.clone();
        let policies=policies.clone();
        let sender = sender.clone();
        let expected_host = expected_host.clone();
        async move {
            assert_eq!(headers[header::HOST], expected_host);
            let authorization = headers[header::AUTHORIZATION].to_str().unwrap();
            assert!(authorization.starts_with("AWS4-HMAC-SHA256 Credential=fixture-access/"));
            let signed = authorization.split_once("SignedHeaders=").unwrap().1;
            assert!(
                signed
                    .split(',')
                    .next()
                    .unwrap()
                    .split(';')
                    .any(|name| name == "host")
            );
            sender.send((method.clone(), uri.path().to_string())).unwrap();
            let path=uri.path();
            if !management {assert!(!path.starts_with("/rustfs/admin/"));return (StatusCode::OK,axum::Json(json!({}))); }
            let mut users=users.lock().unwrap();
            let (status,body)=if path=="/rustfs/admin/v5/users"{
                let id=uri.query().unwrap().split('&').find_map(|v|v.strip_prefix("userId=")).unwrap();
                let user=json!({"name":format!("users/{id}"),"accessKey":id,"policies":[],"policyStatus":{"state":"AVAILABLE"},"groupNames":[],"groupStatus":{"state":"AVAILABLE"},"keyStatus":{"state":"AVAILABLE"},"serviceAccountCount":"0","etag":"user-rev","accessEtag":"initial"});
                assert!(users.insert(id.to_string(),user.clone()).is_none());
                (StatusCode::OK,user)
            }else if let Some(id)=path.strip_prefix("/rustfs/admin/v5/users/"){
                let id=id.trim_end_matches(":setAccess");
                if let Some(user)=users.get_mut(id) {
                    if method==Method::DELETE {
                        assert!(uri.query().unwrap().contains("etag=user-rev"));
                        assert_eq!(user["policies"],json!([]));
                        users.remove(id);
                        (StatusCode::OK,json!({}))
                    }else {
                        if method==Method::POST {
                            assert!(path.ends_with(":setAccess"));
                            let change:Value=serde_json::from_slice(&body).unwrap();
                            assert_eq!(change["etag"],user["accessEtag"]);
                            let detach=change["policies"]==json!([]);
                            if detach {assert_eq!(user["policies"],json!([format!("policies/cosi-pol-{id}")]));}
                            user["policies"]=change["policies"].clone();
                            user["accessEtag"]=if detach {json!("detached")}else{json!("bound")};
                        }
                        (StatusCode::OK,user.clone())
                    }
                }else{(StatusCode::NOT_FOUND,json!({"error":{"code":404,"status":"NOT_FOUND","details":[{"domain":"admin.rustfs.com","reason":"NOT_FOUND"}]}}))}
            }else if path=="/rustfs/admin/v5/policies"{
                let id=uri.query().unwrap().split('&').find_map(|p|p.strip_prefix("policyId=")).unwrap();
                assert_eq!(method,Method::POST);
                let request:Value=serde_json::from_slice(&body).unwrap();
                let mut policy=json!({"name":format!("policies/{id}"),"etag":"policy-rev","builtIn":false});
                let receipt=policy.clone();
                policy["document"]=request["document"].clone();
                assert!(policies.lock().unwrap().insert(id.to_owned(),policy).is_none());
                (StatusCode::OK,receipt)
            }else if let Some(id)=path.strip_prefix("/rustfs/admin/v5/policies/") {
                assert_eq!(method,Method::GET);
                match policies.lock().unwrap().get(id).cloned(){
                    Some(policy)=>(StatusCode::OK,policy),
                    None=>(StatusCode::NOT_FOUND,json!({"error":{"status":"NOT_FOUND"}}))
                }
            }else{(StatusCode::NOT_FOUND,json!({"error":{"status":"NOT_FOUND"}}))};
            (status,axum::Json(body))
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (format!("http://{host}"), receiver, task)
}

fn assert_calls(receiver: &mut Calls, expected: &[(Method, &str)]) {
    let mut observed = Vec::new();
    while let Ok(call) = receiver.try_recv() {
        observed.push(call);
    }
    let observed: Vec<_> = observed
        .iter()
        .map(|(method, path)| (method.clone(), path.as_str()))
        .collect();
    assert_eq!(observed, expected);
}

#[tokio::test]
async fn routes_cosi_operations_after_management_cutover() {
    let (data, mut data_calls, data_task) = listener_fixture(false).await;
    let (management, mut management_calls, management_task) = listener_fixture(true).await;
    let public = "https://s3.example.test";
    let params = HashMap::from([
        ("endpoint".to_string(), data.clone()),
        ("publicEndpoint".to_string(), public.to_string()),
        (
            "objectStoreUserSecretName".to_string(),
            "backend-credentials".to_string(),
        ),
        (
            "objectStoreUserSecretNamespace".to_string(),
            "cosi-system".to_string(),
        ),
    ]);
    let kube = kube_fixture(&params);
    let legacy = Driver::new(kube.clone(), HashMap::new());
    let create = |bucket: &str| {
        Request::new(DriverCreateBucketRequest {
            name: bucket.to_string(),
            parameters: params.clone(),
        })
    };
    let grant = |name: &str| {
        Request::new(DriverGrantBucketAccessRequest {
            name: name.to_string(),
            bucket_id: "cosi-bucket".to_string(),
            authentication_type: AuthenticationType::Key as i32,
            parameters: params.clone(),
        })
    };
    legacy
        .driver_create_bucket(create("cosi-bucket"))
        .await
        .unwrap();
    let missing = legacy
        .driver_grant_bucket_access(grant("ba-legacy"))
        .await
        .unwrap_err();
    assert_eq!(missing.code(), tonic::Code::FailedPrecondition);
    assert_calls(&mut data_calls, &[(Method::PUT, "/cosi-bucket")]);
    let mapping = serde_json::from_value(json!({(data.as_str()):{"endpoint":management}})).unwrap();
    let split = Driver::new(kube, mapping);
    let original = split
        .driver_grant_bucket_access(grant("ba-legacy"))
        .await
        .unwrap()
        .into_inner();
    split
        .driver_create_bucket(create("cosi-new-bucket"))
        .await
        .unwrap();
    let retried = split
        .driver_grant_bucket_access(grant("ba-legacy"))
        .await
        .unwrap()
        .into_inner();
    assert!(
        retried == original,
        "retry changed the original credentials"
    );
    let created = split
        .driver_grant_bucket_access(grant("ba-new"))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(created.credentials["s3"].secrets["endpoint"], public);
    let revoke = |bucket_id: &str| {
        Request::new(DriverRevokeBucketAccessRequest {
            bucket_id: bucket_id.to_string(),
            account_id: original.account_id.clone(),
            revoke_access_context: HashMap::new(),
        })
    };
    let mut unclaimed = revoke("cosi-bucket").into_inner();
    unclaimed.account_id = "not-owned".into();
    unclaimed.revoke_access_context = params.clone();
    assert!(
        split
            .driver_revoke_bucket_access(Request::new(unclaimed))
            .await
            .is_err()
    );
    let wrong_bucket = split
        .driver_revoke_bucket_access(revoke("different-bucket"))
        .await
        .unwrap_err();
    assert_eq!(wrong_bucket.code(), tonic::Code::FailedPrecondition);
    split
        .driver_revoke_bucket_access(revoke("cosi-bucket"))
        .await
        .unwrap();
    split
        .driver_revoke_bucket_access(revoke("cosi-bucket"))
        .await
        .unwrap();
    assert!(
        split
            .driver_grant_bucket_access(grant("ba-legacy"))
            .await
            .is_err()
    );
    split
        .driver_delete_bucket(Request::new(DriverDeleteBucketRequest {
            bucket_id: "cosi-bucket".to_string(),
            delete_context: params.clone(),
        }))
        .await
        .unwrap();

    assert_calls(
        &mut data_calls,
        &[
            (Method::PUT, "/cosi-new-bucket"),
            (Method::DELETE, "/cosi-bucket"),
        ],
    );
    assert_calls(
        &mut management_calls,
        &[
            (Method::GET, "/rustfs/admin/v5/users/ba-legacy"),
            (Method::POST, "/rustfs/admin/v5/users"),
            (Method::GET, "/rustfs/admin/v5/users/ba-legacy"),
            (Method::GET, "/rustfs/admin/v5/policies/cosi-pol-ba-legacy"),
            (Method::POST, "/rustfs/admin/v5/policies"),
            (Method::GET, "/rustfs/admin/v5/policies/cosi-pol-ba-legacy"),
            (Method::POST, "/rustfs/admin/v5/users/ba-legacy:setAccess"),
            (Method::GET, "/rustfs/admin/v5/users/ba-legacy"),
            (Method::GET, "/rustfs/admin/v5/users/ba-legacy"),
            (Method::GET, "/rustfs/admin/v5/users/ba-legacy"),
            (Method::GET, "/rustfs/admin/v5/policies/cosi-pol-ba-legacy"),
            (Method::GET, "/rustfs/admin/v5/users/ba-legacy"),
            (Method::GET, "/rustfs/admin/v5/users/ba-new"),
            (Method::POST, "/rustfs/admin/v5/users"),
            (Method::GET, "/rustfs/admin/v5/users/ba-new"),
            (Method::GET, "/rustfs/admin/v5/policies/cosi-pol-ba-new"),
            (Method::POST, "/rustfs/admin/v5/policies"),
            (Method::GET, "/rustfs/admin/v5/policies/cosi-pol-ba-new"),
            (Method::POST, "/rustfs/admin/v5/users/ba-new:setAccess"),
            (Method::GET, "/rustfs/admin/v5/users/ba-new"),
            (Method::GET, "/rustfs/admin/v5/users/ba-legacy"),
            (Method::GET, "/rustfs/admin/v5/users/ba-legacy"),
            (Method::POST, "/rustfs/admin/v5/users/ba-legacy:setAccess"),
            (Method::GET, "/rustfs/admin/v5/users/ba-legacy"),
            (Method::DELETE, "/rustfs/admin/v5/users/ba-legacy"),
            (Method::GET, "/rustfs/admin/v5/users/ba-legacy"),
        ],
    );
    management_task.abort();
    assert!(management_task.await.unwrap_err().is_cancelled());
    let Err(error) = split
        .driver_grant_bucket_access(grant("ba-management-offline"))
        .await
    else {
        panic!("management outage must fail authorization");
    };
    assert_eq!(error.code(), tonic::Code::Internal);
    split
        .driver_create_bucket(create("cosi-management-offline"))
        .await
        .unwrap();
    assert_calls(
        &mut data_calls,
        &[(Method::PUT, "/cosi-management-offline")],
    );
    data_task.abort();
}

#[tokio::test]
async fn revoke_rejects_changed_grants_hidden_sections_and_unconfirmed_deletes() {
    use rustfs_admin::RustfsAdminClient;
    use std::collections::VecDeque;
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let client = RustfsAdminClient::new_with_base_url(
        format!("http://{}", listener.local_addr().unwrap()),
        "fixture-access",
        "fixture-secret",
    );
    let queue = Arc::new(Mutex::new(VecDeque::<(Method, StatusCode, Value)>::new()));
    let data = queue.clone();
    let router = Router::new().fallback(move |method: Method| {
        let (expected, status, reply) = data.lock().unwrap().pop_front().unwrap();
        assert_eq!(method, expected);
        async move { (status, axum::Json(reply)) }
    });
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let revoke = || client.revoke_grant("alice", "grant", "principal", "access");
    let original = json!({"name":"users/alice","accessKey":"alice","etag":"principal","accessEtag":"access","policies":["policies/grant"],"policyStatus":{"state":"AVAILABLE"},"groupStatus":{"state":"AVAILABLE"},"groupNames":[],"keyStatus":{"state":"AVAILABLE"},"serviceAccountCount":"0"});
    for (field, value) in [
        ("etag", json!("replacement")),
        ("accessEtag", json!("stale")),
        ("policies", json!(["policies/grant", "policies/other"])),
        ("groupNames", json!(["groups/new"])),
        ("serviceAccountCount", json!("1")),
        ("policyStatus", json!({"state":"PERMISSION_DENIED"})),
        ("keyStatus", json!({"state":"UNAVAILABLE"})),
    ] {
        let mut response = original.clone();
        response[field] = value;
        queue
            .lock()
            .unwrap()
            .push_back((Method::GET, StatusCode::OK, response));
        assert!(revoke().await.is_err(), "{field}");
        assert!(queue.lock().unwrap().is_empty());
    }
    queue
        .lock()
        .unwrap()
        .push_back((Method::GET, StatusCode::NOT_FOUND, json!({})));
    assert!(revoke().await.is_err());
    let mut detached = original.clone();
    detached["policies"] = json!([]);
    detached["accessEtag"] = json!("detached");
    for (status, reply) in [
        (StatusCode::OK, json!({"unexpected":true})),
        (StatusCode::ACCEPTED, json!({})),
        (StatusCode::NOT_FOUND, json!({})),
    ] {
        queue.lock().unwrap().extend([
            (Method::GET, StatusCode::OK, detached.clone()),
            (Method::DELETE, status, reply),
        ]);
        assert!(revoke().await.is_err());
        assert!(queue.lock().unwrap().is_empty());
    }
    queue.lock().unwrap().extend([
        (Method::GET, StatusCode::OK, original.clone()),
        (Method::POST, StatusCode::OK, detached),
        (Method::GET, StatusCode::OK, original),
    ]);
    assert!(revoke().await.is_err());
    assert!(queue.lock().unwrap().is_empty());
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn grant_recovery_reuses_the_same_request_and_credential_revision() {
    exercise_grant_recovery(false, false).await;
}

#[tokio::test]
async fn committed_grant_and_revocation_must_replay_publication_receipts() {
    exercise_grant_recovery(true, false).await;
}

#[tokio::test]
async fn generated_policy_publication_must_be_confirmed_before_granting_access() {
    exercise_grant_recovery(true, true).await;
}

async fn exercise_grant_recovery(commit_before_disconnect: bool, generated: bool) {
    use k8s_openapi::api::core::v1::Secret;
    use kube::{Api, api::DeleteParams};
    use rustfs_admin::RustfsAdminClient;
    #[derive(Default)]
    struct State {
        user: Option<Value>,
        policy: Option<Value>,
        writes: HashMap<&'static str, Vec<(String, String)>>,
        receipts: HashMap<String, Value>,
    }
    let state = Arc::new(Mutex::new(State::default()));
    let shared = state.clone();
    let app = Router::new().fallback(move |method: Method, uri: Uri, body: axum::body::Bytes| {
        let shared = shared.clone();
        async move {
            let mut state = shared.lock().unwrap();
            let path = uri.path();
            if path.ends_with("/policies/cosi-pol-ba-retry") {
                return match &state.policy {
                    Some(policy) => (StatusCode::OK, axum::Json(policy.clone())),
                    None => (StatusCode::NOT_FOUND, axum::Json(json!({}))),
                };
            }
            if path.ends_with("/policies/readonly") {
                return (StatusCode::OK, axum::Json(json!({"name":"policies/readonly","document":{}})));
            }
            if method == Method::GET {
                return match &state.user {
                    Some(user) => (StatusCode::OK, axum::Json(user.clone())),
                    None => (StatusCode::NOT_FOUND, axum::Json(json!({"error":{"code":404,"status":"NOT_FOUND","details":[{"domain":"admin.rustfs.com","reason":"NOT_FOUND"}]}}))),
                };
            }
            let change = serde_json::from_slice::<Value>(&body).unwrap_or(Value::Null);
            let query = |key: &str| uri.query().unwrap_or_default().split('&')
                .find_map(|item|item.strip_prefix(key)).unwrap_or_default();
            let action = if method == Method::DELETE {"delete"}
                else if path.ends_with("/users") {"create"}
                else if path.ends_with("/policies") {"policy"}
                else if path.ends_with(":resetSecret") {"reset"}
                else if change["policies"] == json!([]) {"detach"}
                else {"attach"};
            let request_id = change["requestId"].as_str().unwrap_or_else(||query("requestId="));
            let etag = change["etag"].as_str().unwrap_or_else(||query("etag="));
            let writes = state.writes.entry(action).or_default();
            writes.push((request_id.to_string(),etag.to_string()));
            if !commit_before_disconnect && writes.len() == 1 {
                return (StatusCode::SERVICE_UNAVAILABLE, axum::Json(json!({})));
            }
            if let Some(receipt) = state.receipts.get(request_id) {
                return (StatusCode::OK, axum::Json(receipt.clone()));
            }
            let reply = match action {
                "policy" => {
                    assert!(state.policy.is_none(), "a new request must not overwrite the first create");
                    let mut policy = json!({"name":"policies/cosi-pol-ba-retry","etag":"created-policy","builtIn":false});
                    let receipt = policy.clone();
                    policy["document"] = change["document"].clone();
                    state.policy = Some(policy);
                    receipt
                }
                "create" => {
                    let user = json!({"name":"users/ba-retry","accessKey":"ba-retry","etag":"created","accessEtag":"initial","policies":[],"policyStatus":{"state":"AVAILABLE"},"groupStatus":{"state":"AVAILABLE"},"groupNames":[],"keyStatus":{"state":"AVAILABLE"},"serviceAccountCount":"0"});
                    state.user = Some(user.clone());
                    user
                }
                "reset" => {
                    assert_eq!(etag,"created");
                    state.user.as_mut().unwrap()["etag"] = json!("rotated");
                    state.user.as_mut().unwrap()["accessEtag"] = json!("rotated-access");
                    json!({"sessionsRevoked":true,"etag":"rotated","propagationState":"NOT_CONFIGURED"})
                }
                "attach" | "detach" => {
                    let user = state.user.as_mut().unwrap();
                    assert_eq!(etag,user["accessEtag"]);
                    user["policies"] = change["policies"].clone();
                    user["accessEtag"] = json!(if action=="attach"{"attached"}else{"detached"});
                    user.clone()
                }
                "delete" => {
                    assert_eq!(etag,"rotated");
                    state.user = None;
                    json!({})
                }
                _ => unreachable!(),
            };
            state.receipts.insert(request_id.to_owned(), reply.clone());
            if commit_before_disconnect {
                return (StatusCode::SERVICE_UNAVAILABLE, axum::Json(json!({})));
            }
            (StatusCode::OK, axum::Json(reply))
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = RustfsAdminClient::new_with_base_url(&origin, "fixture-access", "fixture-secret");
    let mut values = HashMap::from([
        ("endpoint".into(), origin.clone()),
        (
            "objectStoreUserSecretName".into(),
            "backend-credentials".into(),
        ),
        (
            "objectStoreUserSecretNamespace".into(),
            "cosi-system".into(),
        ),
        ("policy".into(), "readonly".into()),
    ]);
    if generated {
        values.remove("policy");
    }
    let kube = kube_fixture(&values);
    let params = BackendParameters::from_map(&values).unwrap();
    let grant = || grant::grant_bucket_access(&kube, &client, &params, "ba-retry", "photos");
    assert!(grant().await.is_err());
    assert!(grant().await.is_err());
    if generated {
        let other = RustfsAdminClient::new_with_base_url(&origin, "other-access", "fixture-secret");
        assert!(
            grant::grant_bucket_access(&kube, &other, &params, "ba-retry", "photos")
                .await
                .is_err()
        );
        assert!(
            grant::grant_bucket_access(&kube, &client, &params, "ba-retry", "another-bucket")
                .await
                .is_err()
        );
        {
            let state = state.lock().unwrap();
            assert_eq!(state.writes["policy"].len(), 1);
            assert!(!state.writes.contains_key("attach"));
        }
        assert!(grant().await.is_err());
        let state = state.lock().unwrap();
        assert_eq!(state.writes["policy"].len(), 2);
        assert_eq!(state.writes["policy"][0], state.writes["policy"][1]);
    }
    let first = grant().await.unwrap();
    let secrets: Api<Secret> = Api::namespaced(kube.clone(), "cosi-system");
    secrets
        .delete("cosi-cred-ba-retry", &DeleteParams::default())
        .await
        .unwrap();
    assert!(grant().await.is_err());
    let rotated = grant().await.unwrap();
    assert!(first.secret_key != rotated.secret_key);
    let revoke = || grant::revoke_bucket_access(&kube, &client, &params, "ba-retry");
    assert!(revoke().await.is_err());
    assert!(revoke().await.is_err());
    revoke().await.unwrap();
    let observed = state.lock().unwrap();
    let mut ids = std::collections::BTreeSet::new();
    let mut actions = vec!["create", "attach", "reset", "detach", "delete"];
    if generated {
        actions.push("policy");
    }
    for op in actions {
        let calls = &observed.writes[op];
        let expected = if !commit_before_disconnect && op == "detach" {
            3
        } else {
            2
        };
        assert_eq!(calls.len(), expected, "{op}");
        assert!(calls.iter().all(|request| request == &calls[0]), "{op}");
        let id = uuid::Uuid::parse_str(&calls[0].0).unwrap();
        assert_eq!(id.get_version_num(), 4);
        assert_eq!(id.get_variant(), uuid::Variant::RFC4122);
        assert_eq!(id.to_string(), calls[0].0);
        assert!(ids.insert(&calls[0].0));
    }
    assert!(observed.user.is_none());
    server.abort();
}
