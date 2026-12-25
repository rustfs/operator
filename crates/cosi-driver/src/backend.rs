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

//! Admin credential lookup + RustFS admin client construction.

use k8s_openapi::api::core::v1::{ConfigMap, Secret};
use kube::{Api, Client};
use rustfs_admin::RustfsAdminClient;
use serde::Deserialize;
use snafu::Snafu;
use tracing::info;

use crate::parameters::BackendParameters;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ManagementEndpoint {
    pub endpoint: String,
    pub ca_config_map: Option<ConfigMapRef>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigMapRef {
    pub namespace: String,
    pub name: String,
}

#[derive(Debug, Snafu)]
pub enum BackendError {
    #[snafu(display("failed to read Secret {namespace}/{name}: {source}"))]
    SecretLookup {
        namespace: String,
        name: String,
        source: Box<kube::Error>,
    },
    #[snafu(display("secret key missing: {key}"))]
    MissingSecretKey { key: &'static str },
    #[snafu(display("secret key empty: {key}"))]
    EmptySecretKey { key: &'static str },
    #[snafu(display("secret key is not valid utf8: {key}"))]
    InvalidSecretKey { key: &'static str },
    #[snafu(display("failed to read ConfigMap {namespace}/{name}: {source}"))]
    ConfigMapLookup {
        namespace: String,
        name: String,
        source: Box<kube::Error>,
    },
    #[snafu(display("configmap key missing: {key}"))]
    MissingCaData { key: &'static str },
    #[snafu(transparent)]
    ClientBuild {
        source: rustfs_admin::RustfsClientError,
    },
}

fn secret_value<'a>(secret: &'a Secret, keys: &[&'static str]) -> Result<&'a str, BackendError> {
    let data = secret
        .data
        .as_ref()
        .ok_or(BackendError::MissingSecretKey { key: keys[0] })?;
    for key in keys {
        if let Some(bytes) = data.get(*key) {
            let value = std::str::from_utf8(&bytes.0)
                .map_err(|_| BackendError::InvalidSecretKey { key })?;
            if value.is_empty() {
                return Err(BackendError::EmptySecretKey { key });
            }
            return Ok(value);
        }
    }
    Err(BackendError::MissingSecretKey { key: keys[0] })
}

async fn load_ca(kube: &Client, namespace: &str, name: &str) -> Result<String, BackendError> {
    let cms: Api<ConfigMap> = Api::namespaced(kube.clone(), namespace);
    cms.get(name)
        .await
        .map_err(|source| BackendError::ConfigMapLookup {
            namespace: namespace.to_string(),
            name: name.to_string(),
            source: Box::new(source),
        })?
        .data
        .and_then(|mut data| {
            data.remove("ca.crt")
                .or_else(|| data.remove("tls.crt"))
                .or_else(|| data.remove("ca-bundle.crt"))
        })
        .ok_or(BackendError::MissingCaData { key: "ca.crt" })
}

pub async fn client_from_params(
    kube: &Client,
    params: &BackendParameters,
    management: Option<&ManagementEndpoint>,
) -> Result<RustfsAdminClient, BackendError> {
    let secrets: Api<Secret> =
        Api::namespaced(kube.clone(), &params.object_store_user_secret_namespace);
    let secret = secrets
        .get(&params.object_store_user_secret_name)
        .await
        .map_err(|source| BackendError::SecretLookup {
            namespace: params.object_store_user_secret_namespace.clone(),
            name: params.object_store_user_secret_name.clone(),
            source: Box::new(source),
        })?;

    let access_key = secret_value(
        &secret,
        &[
            "accesskey",
            "accessKey",
            "ACCESSKEY",
            "AWS_ACCESS_KEY_ID",
            "access_key",
            "access-key",
            "access_key_id",
            "access-key-id",
            "RUSTFS_ACCESS_KEY",
        ],
    )?;
    let secret_key = secret_value(
        &secret,
        &[
            "secretkey",
            "secretKey",
            "SECRETKEY",
            "AWS_SECRET_ACCESS_KEY",
            "secret_key",
            "secret-key",
            "secret_access_key",
            "secret-access-key",
            "RUSTFS_SECRET_KEY",
        ],
    )?;

    info!(
        endpoint = %params.endpoint,
        secret = %params.object_store_user_secret_name,
        "building RustFS admin client"
    );

    let data_ca = match params.tls_ca_configmap_name.as_deref() {
        Some(name) => {
            let namespace = params
                .tls_ca_configmap_namespace
                .as_deref()
                .unwrap_or(&params.object_store_user_secret_namespace);
            Some(load_ca(kube, namespace, name).await?)
        }
        None => None,
    };
    let client = match data_ca.as_deref() {
        Some(ca) => RustfsAdminClient::new_with_base_url_and_ca_pem(
            &params.endpoint,
            access_key,
            secret_key,
            ca.as_bytes(),
        )?,
        None => RustfsAdminClient::new_with_base_url(&params.endpoint, access_key, secret_key),
    };
    let Some(management) = management else {
        return Ok(client);
    };
    let management_ca = match &management.ca_config_map {
        Some(reference) => Some(load_ca(kube, &reference.namespace, &reference.name).await?),
        None => None,
    };
    Ok(client.with_management_endpoint(
        &management.endpoint,
        management_ca.as_deref().map(str::as_bytes),
        None,
    )?)
}
