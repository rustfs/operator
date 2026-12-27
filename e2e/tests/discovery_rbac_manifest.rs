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

use serde_yaml_ng::Value;
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    process::{Command, Output},
};

const DISCOVERY_ROLE: &str = "rustfs-operator-resource-discovery";

#[test]
fn discovery_schema_declares_resource_namespaces_list() {
    let schema = std::fs::read_to_string(
        repository_root().join("deploy/rustfs-operator/values.schema.json"),
    )
    .expect("Helm values schema exists");
    let schema: serde_json::Value =
        serde_json::from_str(&schema).expect("Helm values schema is valid JSON");
    let namespaces = &schema["properties"]["discovery"]["properties"]["resourceNamespaces"];

    assert_eq!(namespaces["type"].as_str(), Some("array"));
    assert_eq!(namespaces["uniqueItems"].as_bool(), Some(true));
    assert_eq!(namespaces["items"]["type"].as_str(), Some("string"));
    assert_eq!(namespaces["items"]["maxLength"].as_u64(), Some(63));
}

#[test]
fn default_chart_keeps_cluster_wide_secret_and_configmap_discovery() {
    let Some(render) = helm_template(&[]) else {
        return;
    };
    assert!(
        render.status.success(),
        "default chart render failed: {}",
        String::from_utf8_lossy(&render.stderr)
    );
    let documents = yaml_documents(&stdout(&render), "default chart");
    let cluster_role = find_document(&documents, "ClusterRole", "rustfs-operator")
        .expect("default ClusterRole is rendered");
    let rules = cluster_role["rules"]
        .as_sequence()
        .expect("ClusterRole rules are a sequence");
    assert!(
        rules.iter().any(|rule| {
            yaml_strings(&rule["resources"]) == BTreeSet::from(["configmaps", "secrets"])
                && yaml_strings(&rule["verbs"]) == BTreeSet::from(["get", "list", "watch"])
        }),
        "default ClusterRole must keep the cluster-wide Secret and ConfigMap read rule"
    );
    assert!(
        find_document(&documents, "Role", DISCOVERY_ROLE).is_none(),
        "default chart must not create scoped discovery Roles"
    );
    assert!(
        env_values(&documents, "rustfs-operator")
            .iter()
            .all(|(name, _)| name != "OPERATOR_DISCOVERY_RESOURCE_NAMESPACES"),
        "default chart must not set a discovery namespace scope"
    );
}

#[test]
fn chart_without_discovery_values_keeps_cluster_wide_discovery() {
    let chart = chart_without_discovery_values();
    let Some(render) = helm_template_at(chart.path(), &[]) else {
        return;
    };
    assert!(
        render.status.success(),
        "chart without discovery values failed to render: {}",
        String::from_utf8_lossy(&render.stderr)
    );
    let documents = yaml_documents(&stdout(&render), "chart without discovery values");
    let cluster_role = find_document(&documents, "ClusterRole", "rustfs-operator")
        .expect("ClusterRole is rendered without discovery values");
    let rules = cluster_role["rules"]
        .as_sequence()
        .expect("ClusterRole rules are a sequence");
    assert!(
        rules.iter().any(|rule| {
            yaml_strings(&rule["resources"]) == BTreeSet::from(["configmaps", "secrets"])
                && yaml_strings(&rule["verbs"]) == BTreeSet::from(["get", "list", "watch"])
        }),
        "a chart without discovery values must keep the cluster-wide Secret and ConfigMap read rule"
    );
    assert!(
        find_document(&documents, "Role", DISCOVERY_ROLE).is_none(),
        "a chart without discovery values must not create discovery Roles"
    );
    assert!(
        find_document(&documents, "RoleBinding", DISCOVERY_ROLE).is_none(),
        "a chart without discovery values must not create discovery RoleBindings"
    );
    assert!(
        env_values(&documents, "rustfs-operator")
            .iter()
            .all(|(name, _)| name != "OPERATOR_DISCOVERY_RESOURCE_NAMESPACES"),
        "a chart without discovery values must not set a discovery namespace scope"
    );
}

#[test]
fn quoted_discovery_namespaces_render_exact_namespace_strings() {
    for namespace in ["null", "123", "on"] {
        let set = format!("discovery.resourceNamespaces[0]={namespace}");
        let Some(render) = helm_template(&["--set-string", &set]) else {
            return;
        };
        assert!(
            render.status.success(),
            "namespace {namespace} chart render failed: {}",
            String::from_utf8_lossy(&render.stderr)
        );
        let documents = yaml_documents(&stdout(&render), "quoted discovery namespace chart");
        let role = find_document(&documents, "Role", DISCOVERY_ROLE)
            .unwrap_or_else(|| panic!("missing discovery Role for namespace {namespace}"));
        assert_eq!(
            role["metadata"]["namespace"].as_str(),
            Some(namespace),
            "discovery Role namespace must remain the exact string {namespace}"
        );
        let binding = find_document(&documents, "RoleBinding", DISCOVERY_ROLE)
            .unwrap_or_else(|| panic!("missing discovery RoleBinding for namespace {namespace}"));
        assert_eq!(
            binding["metadata"]["namespace"].as_str(),
            Some(namespace),
            "discovery RoleBinding namespace must remain the exact string {namespace}"
        );
        assert_eq!(
            binding["subjects"][0]["namespace"].as_str(),
            Some("default"),
            "ServiceAccount subject namespace must remain the exact string for {namespace}"
        );
        let env = env_values(&documents, "rustfs-operator");
        assert!(
            env.iter().any(|(name, value)| {
                name == "OPERATOR_DISCOVERY_RESOURCE_NAMESPACES" && value == namespace
            }),
            "operator discovery environment must use the exact namespace string {namespace}"
        );
    }
}

#[test]
fn scoped_discovery_replaces_cluster_wide_reads_with_namespaced_rbac() {
    let Some(render) = helm_template(&[
        "--set",
        "discovery.resourceNamespaces={rustfs-system,rustfs-tenants}",
    ]) else {
        return;
    };
    assert!(
        render.status.success(),
        "scoped chart render failed: {}",
        String::from_utf8_lossy(&render.stderr)
    );
    let documents = yaml_documents(&stdout(&render), "scoped chart");
    let cluster_role = find_document(&documents, "ClusterRole", "rustfs-operator")
        .expect("scoped ClusterRole is rendered");
    let rules = cluster_role["rules"]
        .as_sequence()
        .expect("ClusterRole rules are a sequence");
    assert!(
        rules.iter().all(|rule| {
            yaml_strings(&rule["resources"]) != BTreeSet::from(["configmaps", "secrets"])
        }),
        "scoped ClusterRole must omit the cluster-wide Secret and ConfigMap read rule"
    );

    for namespace in ["rustfs-system", "rustfs-tenants"] {
        let role = find_document_in_namespace(&documents, "Role", DISCOVERY_ROLE, namespace)
            .unwrap_or_else(|| panic!("missing discovery Role in {namespace}"));
        let rules = role["rules"]
            .as_sequence()
            .expect("discovery Role rules are a sequence");
        assert_eq!(rules.len(), 1);
        assert_eq!(
            yaml_strings(&rules[0]["resources"]),
            BTreeSet::from(["configmaps", "secrets"])
        );
        assert_eq!(
            yaml_strings(&rules[0]["verbs"]),
            BTreeSet::from(["get", "list", "watch"])
        );

        let binding =
            find_document_in_namespace(&documents, "RoleBinding", DISCOVERY_ROLE, namespace)
                .unwrap_or_else(|| panic!("missing discovery RoleBinding in {namespace}"));
        assert_eq!(binding["roleRef"]["kind"].as_str(), Some("Role"));
        assert_eq!(binding["roleRef"]["name"].as_str(), Some(DISCOVERY_ROLE));
        assert_eq!(
            binding["subjects"][0]["kind"].as_str(),
            Some("ServiceAccount")
        );
        assert_eq!(
            binding["subjects"][0]["name"].as_str(),
            Some("rustfs-operator")
        );
        assert_eq!(
            binding["subjects"][0]["namespace"].as_str(),
            Some("default")
        );
    }

    let env = env_values(&documents, "rustfs-operator");
    assert!(
        env.iter().any(|(name, value)| {
            name == "OPERATOR_DISCOVERY_RESOURCE_NAMESPACES"
                && value == "rustfs-system,rustfs-tenants"
        }),
        "scoped discovery must configure the operator environment"
    );
}

#[test]
fn console_cluster_role_does_not_grant_secret_or_configmap_access() {
    let Some(render) = helm_template(&[]) else {
        return;
    };
    assert!(
        render.status.success(),
        "default chart render failed: {}",
        String::from_utf8_lossy(&render.stderr)
    );
    let documents = yaml_documents(&stdout(&render), "default chart");
    let console_role = find_document(&documents, "ClusterRole", "rustfs-operator-console")
        .expect("Console ClusterRole is rendered");
    let rules = console_role["rules"]
        .as_sequence()
        .expect("Console ClusterRole rules are a sequence");
    assert!(
        rules.iter().all(|rule| {
            let resources = yaml_strings(&rule["resources"]);
            !resources.contains("configmaps")
                && !resources.contains("secrets")
                && !resources.contains("*")
        }),
        "Console ClusterRole must not grant Secret or ConfigMap access"
    );
    assert!(
        rules
            .iter()
            .any(|rule| yaml_strings(&rule["resources"]).contains("services")),
        "Console ClusterRole must keep Service access"
    );
}

#[test]
fn dev_console_cluster_role_does_not_grant_secret_or_configmap_access() {
    let manifest =
        std::fs::read_to_string(repository_root().join("deploy/k8s-dev/console-rbac.yaml"))
            .expect("k8s-dev Console RBAC manifest exists");
    let documents = yaml_documents(&manifest, "k8s-dev console RBAC");
    let console_role = find_document(&documents, "ClusterRole", "rustfs-operator-console")
        .expect("k8s-dev Console ClusterRole is rendered");
    let rules = console_role["rules"]
        .as_sequence()
        .expect("Console ClusterRole rules are a sequence");
    assert!(
        rules.iter().all(|rule| {
            let resources = yaml_strings(&rule["resources"]);
            !resources.contains("configmaps")
                && !resources.contains("secrets")
                && !resources.contains("*")
        }),
        "k8s-dev Console ClusterRole must not grant Secret or ConfigMap access"
    );
    assert!(
        rules
            .iter()
            .any(|rule| yaml_strings(&rule["resources"]).contains("services")),
        "k8s-dev Console ClusterRole must keep Service access"
    );
}

#[test]
fn discovery_schema_rejects_duplicate_or_invalid_namespaces() {
    let Some(duplicate) = helm_template(&[
        "--set",
        "discovery.resourceNamespaces={rustfs-system,rustfs-system}",
    ]) else {
        return;
    };
    assert!(
        !duplicate.status.success(),
        "duplicate discovery namespaces must fail schema validation"
    );

    let Some(invalid) = helm_template(&["--set", "discovery.resourceNamespaces={Bad_Namespace}"])
    else {
        return;
    };
    assert!(
        !invalid.status.success(),
        "invalid discovery namespace labels must fail schema validation"
    );
}

fn repository_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("e2e crate has a repository parent")
        .to_path_buf()
}

fn helm_template(arguments: &[&str]) -> Option<Output> {
    helm_template_at(&repository_root().join("deploy/rustfs-operator"), arguments)
}

fn helm_template_at(chart: &Path, arguments: &[&str]) -> Option<Output> {
    if Command::new("helm").arg("version").output().is_err() {
        assert!(
            std::env::var_os("CI").is_none(),
            "helm must be installed in CI"
        );
        eprintln!("skipping helm template assertions: helm is not installed");
        return None;
    }

    Some(
        Command::new("helm")
            .arg("template")
            .arg("rustfs-operator")
            .arg(chart)
            .args(arguments)
            .output()
            .expect("helm template runs"),
    )
}

fn chart_without_discovery_values() -> tempfile::TempDir {
    let source = repository_root().join("deploy/rustfs-operator");
    let chart = tempfile::tempdir().expect("temporary chart directory is created");
    copy_directory(&source, chart.path());

    let values_path = chart.path().join("values.yaml");
    let values = std::fs::read_to_string(&values_path).expect("chart values file exists");
    let mut values: Value = serde_yaml_ng::from_str(&values).expect("chart values are valid YAML");
    assert!(
        values
            .as_mapping_mut()
            .expect("chart values are a mapping")
            .remove("discovery")
            .is_some(),
        "chart values declare discovery"
    );
    std::fs::write(
        &values_path,
        serde_yaml_ng::to_string(&values).expect("chart values serialize"),
    )
    .expect("chart values are written");
    chart
}

fn copy_directory(source: &Path, destination: &Path) {
    std::fs::create_dir_all(destination).expect("destination directory is created");
    for entry in std::fs::read_dir(source).expect("source directory is readable") {
        let entry = entry.expect("directory entry is readable");
        let target = destination.join(entry.file_name());
        if entry.file_type().expect("entry type is readable").is_dir() {
            copy_directory(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).expect("chart file is copied");
        }
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).expect("helm stdout is UTF-8")
}

fn yaml_documents(input: &str, description: &str) -> Vec<Value> {
    input
        .split("---")
        .filter(|document| !document.trim().is_empty())
        .map(|document| {
            serde_yaml_ng::from_str(document)
                .unwrap_or_else(|error| panic!("{description} contains invalid YAML: {error}"))
        })
        .collect()
}

fn find_document<'a>(documents: &'a [Value], kind: &str, name: &str) -> Option<&'a Value> {
    documents.iter().find(|document| {
        document["kind"].as_str() == Some(kind)
            && document["metadata"]["name"].as_str() == Some(name)
    })
}

fn find_document_in_namespace<'a>(
    documents: &'a [Value],
    kind: &str,
    name: &str,
    namespace: &str,
) -> Option<&'a Value> {
    documents.iter().find(|document| {
        document["kind"].as_str() == Some(kind)
            && document["metadata"]["name"].as_str() == Some(name)
            && document["metadata"]["namespace"].as_str() == Some(namespace)
    })
}

fn env_values(documents: &[Value], deployment_name: &str) -> Vec<(String, String)> {
    let deployment = find_document(documents, "Deployment", deployment_name)
        .expect("operator Deployment is rendered");
    let containers = deployment["spec"]["template"]["spec"]["containers"]
        .as_sequence()
        .expect("Deployment containers are a sequence");
    containers
        .iter()
        .flat_map(|container| {
            container["env"]
                .as_sequence()
                .into_iter()
                .flatten()
                .filter_map(|entry| {
                    Some((
                        entry["name"].as_str()?.to_string(),
                        entry["value"].as_str().unwrap_or_default().to_string(),
                    ))
                })
        })
        .collect()
}

fn yaml_strings(value: &Value) -> BTreeSet<&str> {
    value
        .as_sequence()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect()
}
