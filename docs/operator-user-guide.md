<!--
Copyright 2025 RustFS Team

Licensed under the Apache License, Version 2.0 (the "License");
you may not use this file except in compliance with the License.
You may obtain a copy of the License at

    http://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software
distributed under the License is distributed on an "AS IS" BASIS,
WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
See the License for the specific language governing permissions and
limitations under the License.
-->

# RustFS Operator User Guide

This guide is a technical manual for installing, configuring, and operating the RustFS Kubernetes Operator.

Chinese version: [operator-user-guide.zh-CN.md](operator-user-guide.zh-CN.md)

For Tenant external access, see [Tenant networking](tenant-networking.md): native
Kubernetes YAML/Kustomize and an optional separate Tenant Helm chart. The existing
Tenant CRD is unchanged; these routes are managed by your deployment tooling.

## 1. Overview

RustFS Operator manages RustFS object storage clusters on Kubernetes. Users describe the desired storage cluster with a namespaced `Tenant` custom resource, and the operator reconciles Kubernetes resources needed to run RustFS.

The operator provides:

- `Tenant` CRD (`rustfs.com/v1alpha1`) for declaring RustFS pools, persistence, scheduling, credentials, TLS, logging, encryption, and bootstrap provisioning.
- Controller reconciliation for Tenant ServiceAccounts, Services, StatefulSets, PVC templates, status conditions, and Kubernetes Events.
- Helm chart under `deploy/rustfs-operator/` for production-style installation.
- Operator Console API and UI for management workflows.
- Optional operator STS endpoint for workload identity based temporary RustFS credentials.
- Optional tenant provisioning for canned policies, regular users, and buckets.
- Metrics, health probes, and optional Prometheus Operator resources.

Important service separation:

| Component | Purpose | Default port |
|-----------|---------|--------------|
| RustFS S3 API inside a Tenant | S3-compatible object storage access | `9000` |
| RustFS Tenant Console | Web console for one RustFS Tenant | `9001` |
| Operator Console API/UI | Operator management API and UI | `9090` |
| Operator STS | Temporary credentials endpoint | `4223` |
| Operator observability endpoint | `/metrics`, `/healthz`, `/readyz` | `8080` |

## 2. Architecture Model

A `Tenant` is one RustFS cluster. A Tenant can contain one or more pools, but all pools in the same Tenant form one unified RustFS cluster. Do not use pools as hot/warm/cold storage tiers. If you need separate performance, isolation, lifecycle, or administrative boundaries, create separate Tenants.

When a Tenant is applied, the operator creates and owns:

- one ServiceAccount when `serviceAccountName` is omitted; Tenant workloads receive no
  operator-managed Kubernetes API permissions;
- one headless Service named `{tenant}-hl` for StatefulSet peer DNS;
- one S3 Service named `{tenant}-io` on port `9000`;
- one Tenant Console Service named `{tenant}-console` on port `9001`;
- one StatefulSet per pool;
- PVC templates named `vol-0`, `vol-1`, and so on;
- generated RustFS environment variables such as `RUSTFS_VOLUMES`, `RUSTFS_ADDRESS`, `RUSTFS_CONSOLE_ADDRESS`, and `RUSTFS_CONSOLE_ENABLE`.

## 3. Prerequisites

- Kubernetes v1.30 or newer.
- Helm 3.0 or newer for chart installation.
- A StorageClass that can satisfy the Tenant PVCs.
- `kubectl` configured for the target cluster.
- Access to the configured operator and RustFS images.
- Optional: Prometheus Operator when enabling `ServiceMonitor` or `PrometheusRule`.
- Optional: cert-manager when using cert-manager managed Tenant TLS.

## 4. Install the Operator

Operator STS TLS is enabled while automatic certificate generation is disabled by default.
Before installing, pre-create `sts-tls` in the Operator namespace with `tls.crt`, `tls.key`, and
`ca.crt`. For Kind and other development environments, explicitly opt in to generated
certificates with `--set sts.tls.auto=true`.

Install with the included Helm chart:

```bash
helm install rustfs-operator deploy/rustfs-operator/ \
  --namespace rustfs-system \
  --create-namespace
```

On OpenShift, enable SCC-managed runtime identities for the Operator, Console,
and optional split frontend:

```bash
helm upgrade --install rustfs-operator deploy/rustfs-operator/ \
  --namespace rustfs-system \
  --create-namespace \
  --set openshift.enabled=true
```

This follows the MinIO Operator installation behavior: chart-managed
Deployments omit their Pod and container `securityContext`, allowing the
namespace SecurityContextConstraints (SCC) to assign an allowed UID and
FSGroup. This is manifest compatibility, not an OpenShift certification claim.
Generic Kubernetes installations must keep the default
`openshift.enabled=false` behavior. The current target is `restricted-v2`;
`restricted-v3` also requires `spec.hostUsers: false`. The Operator sets that
field on chart-managed Deployments when `openshift.enabled=true`, and on Tenant
StatefulSets when `spec.hostUsers` is set or when an OpenShift-style empty
security-context pair delegates identity to SCC.

SCC-compatible manifests are insufficient when the server image assumes UID
`10001`. Before deploying a Tenant, use an arbitrary-UID-compatible image whose
writable image-layer directories, including `/data` and `/logs`, are owned by
group `0` and give the group the same permissions as the owner. An image with
those directories owned by `10001:10001` and mode `0750` remains incompatible;
the Operator cannot repair image filesystem ownership.

Keep the optional split frontend disabled unless its image is independently
verified for arbitrary-UID nginx runtime paths and unprivileged port binding.
SCC-assigned identity alone cannot repair an incompatible frontend image.

Verify the operator and Console pods:

```bash
kubectl get pods -n rustfs-system
kubectl logs -n rustfs-system \
  -l app.kubernetes.io/name=rustfs-operator,app.kubernetes.io/component=operator \
  -f
```

Upgrade an existing installation:

```bash
# Helm does not upgrade CRDs stored in a chart's crds/ directory.
kubectl apply --server-side --force-conflicts \
  --field-manager=rustfs-operator-crd-upgrade \
  -f deploy/rustfs-operator/crds/tenant-crd.yaml
kubectl apply --server-side --force-conflicts \
  --field-manager=rustfs-operator-crd-upgrade \
  -f deploy/rustfs-operator/crds/policybinding-crd.yaml
helm upgrade rustfs-operator deploy/rustfs-operator/ \
  --namespace rustfs-system
```

Apply the CRDs before upgrading the Operator so the API server accepts fields
introduced by the new controller version. Review CRD changes carefully; CRDs
are cluster-scoped and shared by all Tenant namespaces. The dedicated field
manager deliberately takes ownership of the chart-managed CRD fields so this
upgrade also works for CRDs originally created by Helm.

When enabling OpenShift support on an existing installation, keep this order:
apply both CRDs, upgrade the chart with `openshift.enabled=true`, wait for the
Operator and Console rollouts, and only then update Tenant security contexts.
Before upgrading the controller, inventory every explicit empty pair at Tenant
and Pool scope:

```bash
kubectl get tenants.rustfs.com -A -o json | jq -r '
  def empty_object: type == "object" and length == 0;
  .items[] as $tenant |
  ([
    (select(($tenant.spec | has("securityContext")) and
            ($tenant.spec | has("containerSecurityContext")) and
            ($tenant.spec.securityContext | empty_object) and
            ($tenant.spec.containerSecurityContext | empty_object)) | "spec"),
    ($tenant.spec.pools[]? |
      select((has("securityContext")) and
             (has("containerSecurityContext")) and
             (.securityContext | empty_object) and
             (.containerSecurityContext | empty_object)) |
      "pool:" + .name)
  ]) as $locations |
  select($locations | length > 0) |
  [$tenant.metadata.namespace, $tenant.metadata.name, ($locations | join(","))] |
  @tsv'
```

This release deliberately changes a paired `{}`/`{}` from "inherit Operator
defaults" to "delegate to platform admission". A lone empty object keeps the
legacy behavior. Treat every reported pair as a breaking migration decision:
remove both fields before upgrading when Operator defaults should remain, or
keep both only after validating the target SCC and image.

The chart upgrade does not rewrite Tenant or PVC API objects. Converting an
existing Pool to the paired empty security contexts changes its StatefulSet Pod
template and rolls that Pool. A changed SCC-assigned FSGroup can also make
kubelet or the CSI driver update volume ownership on first mount; large volumes
can start slowly, and storage with incompatible `fsGroupPolicy`, root-squash, or
permission behavior can fail to mount or write. Test the StorageClass with
existing data, keep a recoverable backup, and schedule a maintenance window. A
single-replica Tenant can be unavailable during restart and a multi-replica
Tenant temporarily runs with reduced capacity.

Do not downgrade to a controller that restores fixed UID/GID defaults for the
empty pair, because OpenShift SCC may reject that rollback. Roll forward, or
restore an SCC-valid complete security context before downgrading. Disabling
`openshift.enabled` or rolling back to a chart without the profile also
reintroduces fixed Operator/Console identities and rolls those Deployments; do
that only if the namespace SCC allows the fixed IDs.

Existing manifests that omit `users[].credsSecret` remain compatible. Wait for
the new Operator rollout to complete before relying on an explicit user Secret
reference; older binaries continue using the same-name Secret convention.

This release adds secure defaults to generated RustFS Pods and containers.
Existing compatible Tenants whose StatefulSet templates do not already contain
those values will roll on their next reconciliation. Schedule the upgrade in a
maintenance window: a single-replica Tenant can be unavailable during restart,
and a multi-replica Tenant temporarily runs with reduced capacity. Verify every
Tenant image first. Known incompatible images are blocked before rollout, and
mutable tags, digest references, or custom repositories are blocked whenever
the effective profile is `RuntimeDefault` unless the Tenant carries an
image-bound acknowledgement. Before upgrade, either pin a verified RustFS
1.0.0 or later release tag, or verify the effective image and set
`operator.rustfs.com/runtime-default-image-ack` to that exact image reference.

The Operator also removes legacy Tenant workload Roles and RoleBindings and
disables automatic Kubernetes API token mounting for its generated
ServiceAccounts. Existing default-ServiceAccount Tenants roll once to apply the
Pod template change. A custom image that calls the Kubernetes API must migrate
before upgrade: create a user-owned ServiceAccount with the required token
projection, bind a least-privilege Role under names other than the legacy
`{tenant}-role` and `{tenant}-role-binding`, and set `spec.serviceAccountName`.
Granting RBAC to the generated ServiceAccount is insufficient because its Pod
template disables token mounting. `createServiceAccountRbac` is retained only
as an ignored compatibility field.

The built-in RustFS image fallback is now `rustfs/rustfs:1.0.0`, replacing
`rustfs/rustfs:1.0.0-beta.10`. A Tenant that omits `spec.image` and has no
`TENANT_RUSTFS_IMAGE` Operator environment override will therefore roll to that
pinned release on reconciliation. Set `spec.image` explicitly when you want to
control future RustFS upgrades independently of the Operator default.

Treat this as a one-way workload security migration. After the new Operator has
reconciled a Tenant, do not downgrade directly to an Operator version that
predates these restricted defaults. An older controller omits the new seccomp
and container security fields and recreates the legacy broad workload RBAC:
restricted admission may reject the Pod update, while a cluster without it can
roll the workload back to weaker settings. Recover by rolling forward to this
version or a newer fixed version.

Uninstall:

```bash
helm uninstall rustfs-operator --namespace rustfs-system
```

## 5. Helm Configuration

Use a values file for repeatable installation:

```bash
helm upgrade --install rustfs-operator deploy/rustfs-operator/ \
  --namespace rustfs-system \
  --create-namespace \
  -f values.yaml
```

Common chart sections:

| Section | Purpose |
|---------|---------|
| `openshift` | SCC-compatible rendering for the Operator, Console, and optional frontend Deployments. Disabled by default. |
| `operator` | Operator Deployment replicas, image, resources, probes, metrics, scheduling, leader election, and tenant monitoring. |
| `sts` | Operator STS endpoint, service port, TokenReview audience, and TLS handling. |
| `serviceAccount` / `rbac` | Operator ServiceAccount and RBAC creation. |
| `discovery` | Optional `resourceNamespaces` list restricting Secret and ConfigMap metadata watches and reads to selected namespaces. Empty keeps cluster-wide discovery. |
| `console` | Operator Console backend/UI Deployment, service, session encryption secret, ingress, resources, and optional split frontend. |
| `clusterDomain` | Kubernetes cluster DNS domain used for Tenant peer URLs, generated TLS SANs, and operator STS auto TLS. Defaults to `cluster.local`. |
| `namespace` | Namespace override for chart resources; defaults to the Helm release namespace. |
| `commonLabels` / `commonAnnotations` | Labels and annotations added to chart-managed resources. |

The unauthenticated STS and Console login routes use separate, per-process admission controls.
Their Helm settings are `sts.admission` and `console.loginAdmission`; each configures requests per
second, burst capacity, maximum in-flight requests, body size, and end-to-end timeout. Defaults are
5 requests/second, burst 10, 16 in flight, 64 KiB, and 30 seconds. Because limits are per process,
aggregate STS capacity increases with `operator.replicas` and aggregate login capacity increases
with `console.replicas`. Within a process, every client and tenant path for an endpoint shares the
same token bucket and concurrency pool. This is a global load-shedding ceiling, not a per-client
fairness guarantee: one busy or malicious source can exhaust the local allowance and cause other
clients or tenants routed to that process to be rejected. Enforce source-aware fairness at a trusted
ingress or another identity-aware layer when required.

Example production-oriented values:

```yaml
clusterDomain: cluster.local

operator:
  replicas: 2
  image:
    repository: registry.example.com/rustfs/operator
    tag: 0.0.6
  resources:
    requests:
      cpu: 200m
      memory: 256Mi
    limits:
      cpu: 1000m
      memory: 1Gi
  tenantMonitor:
    enabled: true
    intervalSeconds: 300
  serviceMonitor:
    enabled: true

console:
  enabled: true
  replicas: 1
  jwtSecret: "<stable-base64-or-random-secret>"
  loginAdmission:
    requestsPerSecond: 5
    burst: 10
    maxInFlight: 16
    bodyLimitBytes: 65536
    timeoutSeconds: 30
  ingress:
    enabled: true
    className: nginx
    hosts:
      - host: console.example.com

sts:
  enabled: true
  audience: sts.rustfs.com
  admission:
    requestsPerSecond: 5
    burst: 10
    maxInFlight: 16
    bodyLimitBytes: 65536
    timeoutSeconds: 30
  tls:
    enabled: true
    auto: false
```

Notes:

- `operator.leaderElect` can be unset. The chart enables leader election automatically when `operator.replicas > 1`.
- Keep `console.replicas=1`. Console sessions are stored in process, and the chart uses a Recreate rollout so upgrades invalidate existing sessions without mixing incompatible cookie formats. Custom deployments must preserve both constraints.
- When upgrading from a release configured with multiple Console replicas, set `console.replicas=1` first; expect brief Console downtime and require users to sign in again. Before rolling back to a release without server-side sessions, scale the Console Deployment to zero, perform the rollback, then restore one replica so incompatible cookie formats never overlap.
- Keep `CONSOLE_COOKIE_SECURE` enabled for production HTTPS. Only disable it for local HTTP testing.
- `sts.tls.auto=false` is the default. Pre-create `sts-tls` with externally issued `tls.crt`, `tls.key`, and `ca.crt`; otherwise startup fails with an actionable error. Replace that Secret to rotate the certificate manually. A valid replacement is hot-loaded within five minutes while refresh errors retain the last valid configuration.
- Set `sts.tls.auto=true` explicitly for Kind or other development environments that should use an Operator-managed self-signed CA. Server certificates are valid for one year and rotate 30 days before expiry while retaining the same ten-year CA. The Operator-managed `sts-tls` Secret stores `ca.key` so leaf renewal can reuse the CA without breaking existing client trust; operations must keep this sensitive key within the intended security boundary when replicating or backing up the Secret. The CA changes only during legacy-policy migration or in its own 30-day renewal window. A legacy Operator-managed Secret does not contain `ca.key` and is replaced once after upgrade, so refresh clients that trust its `ca.crt`. Use the CA-expiry metric to plan a coordinated trust update when the ten-year CA approaches expiry. With `rbac.create=true`, the chart creates a namespaced Role in the Operator namespace that grants `get` on `sts-tls` whenever STS TLS is enabled; when `sts.tls.auto=true` it also grants namespaced Secret `create` and `update` restricted to `sts-tls`. Other Secret and ConfigMap access stays read-only or limited to `discovery.resourceNamespaces`. With `rbac.create=false`, provide an equivalent Role and RoleBinding for the Operator ServiceAccount: namespaced Secret `get` restricted to `sts-tls`, plus namespaced Secret `create` and `update` on `sts-tls` when `sts.tls.auto=true`.
- Monitor `rustfs_operator_sts_tls_certificate_expiry_timestamp_seconds` and `rustfs_operator_sts_tls_ca_expiry_timestamp_seconds`.

## 6. Create a Tenant

For local development, choose a RustFS image with Admin V5 and an embedded Console that reads the S3 and STS endpoint settings. Replace the example image tag before deployment. The three `spec.env` entries below assume the two local port forwards shown in this section.

```yaml
apiVersion: rustfs.com/v1alpha1
kind: Tenant
metadata:
  name: dev-minimal
  namespace: default
spec:
  image: rustfs/rustfs:1.0.0
  env:
    - name: RUSTFS_CONSOLE_S3_ENDPOINT
      value: "http://127.0.0.1:9000"
    - name: RUSTFS_CONSOLE_STS_ENDPOINT
      value: "http://127.0.0.1:9000"
    - name: RUSTFS_CORS_ALLOWED_ORIGINS
      value: "http://127.0.0.1:9001"
  pools:
    - name: dev-pool
      servers: 1
      persistence:
        volumesPerServer: 1
```

Apply and verify:

```bash
kubectl apply -f tenant.yaml
kubectl get tenant dev-minimal
kubectl get pods,pvc,svc -l rustfs.tenant=dev-minimal
```

Wait for pods:

```bash
kubectl wait --for=condition=ready pod \
  -l rustfs.tenant=dev-minimal \
  --timeout=300s
```

Access the Tenant S3 API:

```bash
kubectl port-forward svc/dev-minimal-io 9000:9000
```

Keep that port forward running and start the Console port forward in a second terminal. Open `http://127.0.0.1:9001` in the browser.

```bash
kubectl port-forward svc/dev-minimal-console 9001:9001
```

Use examples in `examples/` as starting points:

| Example | Use case |
|---------|----------|
| `examples/minimal-dev-tenant.yaml` | Smallest valid development Tenant. |
| `examples/secret-credentials-tenant.yaml` | Secret-based admin credentials. |
| `examples/provisioning-tenant.yaml` | Bootstrap policies, users, and buckets. |
| `examples/production-ha-tenant.yaml` | High-availability production-style layout. |
| `examples/multi-pool-tenant.yaml` | Multiple pools in one unified Tenant cluster. |
| `examples/custom-rbac-tenant.yaml` | Custom ServiceAccount and RBAC patterns. |

## 7. Tenant Configuration Reference

### 7.1 Tenant Identity

Tenant names must be DNS-1035 compatible and no longer than 55 characters because the operator derives Service names such as `{tenant}-console`.

Use lowercase names that start with a letter and contain only lowercase letters, digits, and `-`.

### 7.2 Pool Configuration

`spec.pools` is required. Each pool creates one StatefulSet.

Key fields:

| Field | Purpose |
|-------|---------|
| `name` | Pool name used in labels, StatefulSet names, and peer DNS. Must be unique in the Tenant. |
| `servers` | Number of RustFS pods in the pool. Must be greater than `0`. Immutable after creation. |
| `persistence.volumesPerServer` | Number of PVCs mounted into each server. Must be greater than `0`. Immutable after creation. |
| `persistence.volumeClaimTemplate` | PVC spec used for each generated volume. Set storage size, access modes, and StorageClass at creation; these fields are immutable afterward. |
| `persistence.path` | Base mount path. Defaults to `/data`; mounted paths become `{path}/rustfs0`, `{path}/rustfs1`, and so on. |
| `nodeSelector`, `affinity`, `tolerations`, `topologySpreadConstraints` | Pool-level scheduling controls. |
| `resources` | Container resource requests and limits for the pool. |
| `priorityClassName` | Pool-level priority class override. |

Operator admission checks:

- `servers` and `persistence.volumesPerServer` must be greater than `0`.
- Pool names must be unique.
- Pool peer DNS labels must fit Kubernetes DNS label limits.
- Existing pool `servers` and `volumesPerServer` cannot be changed in place.

The operator does not validate whether a RustFS storage layout, erasure set size, or storage class parity is supported. RustFS performs those checks when the Tenant workload starts.

Example:

```yaml
spec:
  pools:
    - name: pool-0
      servers: 4
      persistence:
        volumesPerServer: 4
        volumeClaimTemplate:
          accessModes: ["ReadWriteOnce"]
          resources:
            requests:
              storage: 100Gi
          storageClassName: fast-ssd
      resources:
        requests:
          cpu: "2"
          memory: 8Gi
        limits:
          cpu: "4"
          memory: 16Gi
```

### 7.3 Credentials

For production, use `spec.credsSecret`. The Secret must be in the same namespace as the Tenant and contain `accesskey` and `secretkey` keys. Both values must be valid UTF-8 without NUL bytes and at least 8 UTF-8 bytes after trimming.

```yaml
apiVersion: v1
kind: Secret
metadata:
  name: rustfs-admin-creds
  namespace: storage
type: Opaque
stringData:
  accesskey: "replace-with-access-key"
  secretkey: "replace-with-secret-key"
---
apiVersion: rustfs.com/v1alpha1
kind: Tenant
metadata:
  name: rustfs-a
  namespace: storage
spec:
  credsSecret:
    name: rustfs-admin-creds
  pools:
    - name: pool-0
      servers: 2
      persistence:
        volumesPerServer: 2
```

Credential priority:

1. `spec.credsSecret`.
2. Explicit `RUSTFS_ACCESS_KEY` and `RUSTFS_SECRET_KEY` in `spec.env`.
3. RustFS built-in defaults. Use defaults only for development.

#### Dedicated internode RPC Secret

For production, configure `spec.rpcSecret` so internode RPC authentication does
not depend on the administrator credentials. Keep the Secret in the Tenant
namespace. The Secret does not need a Tenant routing label:

```yaml
apiVersion: v1
kind: Secret
metadata:
  name: rustfs-rpc-auth
  namespace: storage
type: Opaque
stringData:
  rpc-secret: "replace-with-a-dedicated-rpc-secret"
---
apiVersion: rustfs.com/v1alpha1
kind: Tenant
metadata:
  name: rustfs-a
  namespace: storage
spec:
  rpcSecret:
    name: rustfs-rpc-auth
    key: rpc-secret
  # pools: ...
```

The selected value must be valid UTF-8, non-blank, contain no NUL bytes, and
must not be `rustfsadmin`. Secret updates enqueue every Tenant whose spec
references that Secret, including when multiple Tenants share it. When the
configured Secret passes validation, the Operator reports
`RpcAuthReady=True`. Updating the Secret does not change the environment of
already-running Pods; coordinated restart and hot reload are outside this
feature.

#### OIDC custom CA trust

Use `spec.oidc.extraCaCertSecretRef` when the RustFS OIDC provider is signed by
a private CA. The Secret must be in the Tenant namespace and the selected key
must contain one or more PEM-encoded CA certificates:

```yaml
apiVersion: v1
kind: Secret
metadata:
  name: oidc-extra-ca
  namespace: storage
type: Opaque
stringData:
  ca.crt: |
    -----BEGIN CERTIFICATE-----
    ...
    -----END CERTIFICATE-----
---
apiVersion: rustfs.com/v1alpha1
kind: Tenant
metadata:
  name: rustfs-a
  namespace: storage
spec:
  image: rustfs/rustfs:1.0.0
  oidc:
    extraCaCertSecretRef:
      name: oidc-extra-ca
      # key defaults to ca.crt
  # pools: ...
```

The Operator validates every certificate before applying workloads, mounts the
selected key at `/var/run/rustfs/oidc-extra-ca/ca.pem`, and sets
`RUSTFS_EXTRA_CA_CERT` to that path. The volume intentionally does not use a
`subPath`, so Kubernetes can project Secret updates into running Pods. Secret
updates enqueue all referencing Tenants and do not trigger a Pod rollout.
This feature targets RustFS GA and later images. A valid managed configuration
reports `OidcTrustReady=True`. This condition confirms that the configured
Secret key contained a valid CA bundle during the latest reconciliation. It
does not confirm that every Pod has observed the same Secret version or that
the OIDC provider is reachable.

Kubernetes projects an updated Secret to each Pod independently. Rotate a CA by
first publishing a bundle that contains both the current and replacement roots.
Wait until every RustFS Pod has observed that bundle and verify OIDC discovery,
JWKS retrieval, and login before switching the provider certificate. Remove the
old root only after every Pod trusts the replacement root. An invalid in-place
Secret update can reach a Pod before the Operator reports
`OidcTrustReady=False`.

This setting only extends trust for RustFS outbound OIDC connections. It is
separate from `spec.tls.caTrust`, which configures process-wide TLS and server
mTLS trust. When this field is omitted, an explicitly supplied
`RUSTFS_EXTRA_CA_CERT` in `spec.env` remains unmanaged and is passed through.

#### Additional volumes and mounts

Use `spec.additionalVolumes` and `spec.additionalVolumeMounts` for files that do
not have a dedicated Tenant field. The fields use the Kubernetes `Volume` and
`VolumeMount` schemas and apply to the RustFS container in every Pool:

```yaml
spec:
  env:
    - name: RUSTFS_EXTRA_CA_CERT
      value: /etc/rustfs/custom-ca/ca.crt
  additionalVolumes:
    - name: custom-ca
      secret:
        secretName: custom-ca
        items:
          - key: ca.crt
            path: ca.crt
  additionalVolumeMounts:
    - name: custom-ca
      mountPath: /etc/rustfs/custom-ca
      readOnly: true
  # pools: ...
```

Every additional mount must reference an additional volume. The Operator also
rejects duplicate names, relative paths, `..` path components, equivalent paths,
and any parent, child, or equal relationship with operator-managed data,
logging, TLS, and OIDC mounts. Kubernetes validates the volume source and
projects Secret and ConfigMap updates. Avoid `subPath` when projected updates
must reach running Pods. Changing either field changes the StatefulSet Pod
template and starts a rolling update. Install the updated CRD before applying a
Tenant that uses these fields.

### 7.4 Workload Settings

Useful Tenant-level fields:

| Field | Purpose |
|-------|---------|
| `image` | RustFS server image. Defaults to `TENANT_RUSTFS_IMAGE`, then the pinned fallback `rustfs/rustfs:1.0.0`. |
| `imagePullSecret` | Image pull Secret reference. |
| `imagePullPolicy` | RustFS image pull policy. |
| `scheduler` | Custom scheduler name. |
| `env` | Additional RustFS container environment variables. Do not override operator-managed variables. |
| `oidc` | OIDC-specific settings, including a namespaced custom CA Secret for outbound OIDC trust. |
| `additionalVolumes` | Additional Kubernetes volumes for every RustFS Pod. |
| `additionalVolumeMounts` | Additional mounts for the RustFS container in every Pool. |
| `serviceAccountName` | Custom ServiceAccount for RustFS pods. |
| `createServiceAccountRbac` | Deprecated compatibility field; ignored. Manage any custom ServiceAccount RBAC explicitly. |
| `priorityClassName` | Tenant-level priority class. |
| `lifecycle` | Kubernetes container lifecycle hooks. |
| `readinessProbe` | Optional readiness timing overrides for every RustFS Pool. |
| `podAnnotations` | String annotations for the Pod template of every Pool. The Operator reserves `operator.rustfs.com/tls-hash` for certificate rotation. |
| `podManagementPolicy` | StatefulSet pod management policy. |
| `podDeletionPolicyWhenNodeIsDown` | Node-down pod deletion behavior. |
| `disablePodDisruptionBudget` | Set to `true` to stop creating per-pool PodDisruptionBudgets and delete the ones the operator created. |
| `securityContext` | Pod SecurityContext overrides for all RustFS Pools. |
| `containerSecurityContext` | RustFS container SecurityContext overrides for all Pools. |
| `hostUsers` | Optional Pod `hostUsers`. `false` isolates the user namespace (`restricted-v3`). An OpenShift empty security-context pair also defaults this to `false`. |
| `network` | Optional Service `ipFamilyPolicy`/`ipFamilies` and RustFS listen addresses. Omitted Tenants keep IPv4 `0.0.0.0` listen addresses. IPv6 or dual-stack clusters should set `ipFamilies: [IPv6]` or `ipFamilyPolicy: PreferDualStack` so Services and `RUSTFS_ADDRESS` use `[::]`. `ipFamilies` is ordered and its first entry is the primary family; changing the primary family or removing an explicit list recreates Tenant Services and can briefly interrupt endpoints. |

Both fields are also available on each `spec.pools[]` entry. Pool values are
merged over Tenant values, which are merged over the Operator's defaults. By
default, generated workloads set `runAsNonRoot: true`, use the
`RuntimeDefault` seccomp profile, disable privilege escalation, and drop all
Linux capabilities. These defaults satisfy the corresponding Kubernetes Pod
Security `restricted` controls. Explicit overrides can relax them and may then
be rejected by cluster admission policy. For legacy compatibility, an explicit
`runAsUser: 0` with `runAsNonRoot: false` remains supported and emits an
Operator warning; omitting `runAsNonRoot` with UID 0 derives the same value.
Migrate these workloads to a non-zero UID; root workloads cannot run in a
`restricted` namespace.

On OpenShift, use explicit empty objects at Pool level to delegate the runtime
identity and container security settings to the namespace SCC, following the
MinIO Operator contract:

```yaml
spec:
  hostUsers: false
  pools:
    - name: pool-0
      securityContext: {}
      containerSecurityContext: {}
```

See `examples/openshift-tenant.yaml`. The distinction between omission and an
explicit empty pair is intentional: omission requests the RustFS defaults;
the paired `{}`/`{}` requests SCC ownership. A lone empty object retains the
defaults for compatibility. Do not use the pair on generic Kubernetes unless
another admission controller supplies equivalent settings. Updating an
existing Pool to this form rolls its StatefulSet Pods. The example uses a
placeholder image deliberately; replace it only with a verified
arbitrary-UID-compatible RustFS image.

`RuntimeDefault` also requires a RustFS image that can run under the runtime's
default seccomp profile. `rustfs/rustfs:1.0.0-beta.8` is not compatible because
its Tokio runtime enables io_uring; use a build containing
[rustfs/rustfs#4364](https://github.com/rustfs/rustfs/pull/4364) or later.
The Operator conservatively blocks official RustFS `1.0.0-alpha.*` images and
beta.1 through beta.8, including their `-glibc` variants, when the effective
seccomp profile is `RuntimeDefault`, before it creates or rolls a StatefulSet.
This gate covers the official Docker Hub, GHCR, and Quay repositories. A
compatible `Localhost` profile remains an explicit advanced override. Mutable
official tags such as `latest`, untagged images, custom repositories, and every
digest reference (including `tag@digest`) cannot be version-verified. The
Operator blocks those references under `RuntimeDefault` unless the Tenant
annotation `operator.rustfs.com/runtime-default-image-ack` exactly matches the
effective image reference. This dedicated acknowledgement is bound to the
reference and must be updated whenever the reference changes; an existing
seccomp setting is not treated as image approval. For example:

```yaml
metadata:
  annotations:
    operator.rustfs.com/runtime-default-image-ack: "registry.example.com/rustfs/rustfs@sha256:<digest>"
spec:
  image: "registry.example.com/rustfs/rustfs@sha256:<digest>"
```

Use the raw YAML editor or `kubectl` to set the annotation after verifying the
image. A matching acknowledgement may also be used with a mutable tag, but the
tag can later resolve to different content without changing the annotation;
that is an explicit acceptance of the residual risk. Prefer an immutable digest
in production. The acknowledgement never overrides a known-incompatible
official alpha or beta.1 through beta.8 reference without a digest. For
`tag@digest`, Kubernetes pulls by digest, so the digest is authoritative and the
complete reference may be acknowledged after that exact digest is verified.

Install the profile on every node where RustFS can be scheduled, then configure
the runtime-relative profile path. For example:

```yaml
spec:
  securityContext:
    seccompProfile:
      type: Localhost
      localhostProfile: profiles/rustfs-io-uring.json
```

Valid seccomp and AppArmor profile types are `RuntimeDefault`, `Localhost`, and
`Unconfined`. `Localhost` requires a non-empty `localhostProfile`; the other
types must not set it. A seccomp Localhost profile must be a relative descending
path with no `..` component. An AppArmor Localhost profile must have no leading
or trailing whitespace and must not exceed 4095 bytes. The Operator rejects an
invalid value before creating or rolling a StatefulSet.

`readOnlyRootFilesystem` is supported as an override but is not enabled by
default; users enabling it must provide writable runtime paths such as `/logs`
and `/tmp` as required by their image configuration.

The dedicated Console security form manages the legacy Pod-level UID/GID fields
only. Configure `seccompProfile`, `containerSecurityContext`, and Pool-level
overrides through the Console raw YAML editor or `kubectl`.

The operator reserves these environment variables and manages them automatically:

- `RUSTFS_VOLUMES`
- `RUSTFS_ADDRESS`
- `RUSTFS_CONSOLE_ADDRESS`
- `RUSTFS_CONSOLE_ENABLE`
- `RUSTFS_ADMIN_LEGACY_ON_S3` is fixed to `false` to enable Admin V5 on `{tenant}-console:9001` and keep management routes off `{tenant}-io:9000`. A conflicting `spec.env` entry is ignored.
- `RUSTFS_KMS_*` variables; use `spec.encryption` instead.
- `RUSTFS_EXTRA_CA_CERT` when `spec.oidc.extraCaCertSecretRef` is configured.
- TLS-related RustFS variables when Tenant TLS is enabled.

With separate browser origins, set `RUSTFS_CONSOLE_S3_ENDPOINT` and `RUSTFS_CONSOLE_STS_ENDPOINT` in `spec.env` to the browser-accessible S3 and RustFS STS URLs. Set both even when they share the same data endpoint. Include the exact Tenant Console origin, including scheme and any non-default port, in `RUSTFS_CORS_ALLOWED_ORIGINS`. The Operator does not infer external URLs from Service DNS or listener addresses. Use HTTPS outside local development, restrict access to the management Service and configure certificates for the names clients use, including `{tenant}-console.{namespace}.svc.{clusterDomain}` for Operator access with Tenant TLS.

If a same-origin proxy already routes STS, signed S3 requests and presigned downloads to the data listener, the three browser settings can stay unset. Keep the embedded Console and Admin V5 on the management listener and preserve the signed host and path.

For a single-pool single-node single-disk Tenant, `RUSTFS_VOLUMES` is rendered as the local data path, for example `/data/rustfs0`. Multi-pool tenants and other layouts render peer DNS URLs through the Tenant headless Service and are validated by RustFS at runtime. Set the Helm chart `clusterDomain` value when the Kubernetes cluster DNS domain is not `cluster.local`; the same domain is used for generated TLS SANs.

Multi-pool Tenants cannot contain a single-node single-disk pool. The Operator rejects this topology before applying pool workloads, including expansion from a standalone single-node single-disk Tenant. Every pool in a multi-pool Tenant must have at least two storage endpoints (`servers × volumesPerServer >= 2`); different pool sizes and single-node multi-disk pools remain allowed, subject to RustFS erasure-set and parity validation.

`podDeletionPolicyWhenNodeIsDown` accepts:

- `DoNothing`: do not delete pods automatically.
- `Delete`: request a best-effort normal pod delete; this does not force-release a StatefulSet identity when the kubelet is unreachable.
- `ForceDelete`: force delete the pod with `gracePeriodSeconds=0`.
- `DeleteStatefulSetPod`: Longhorn-compatible force delete for StatefulSet pods stuck on down nodes.
- `DeleteDeploymentPod`: Longhorn-compatible force delete for Deployment pods stuck on down nodes.
- `DeleteBothStatefulSetAndDeploymentPod`: Longhorn-compatible force delete for both StatefulSet and Deployment pods.

Force deletion can have data consistency implications. Use it only when the storage backend and operational procedure are designed for that failure mode. Force deletion requires the Node object to be deleted or marked with an effective `node.kubernetes.io/out-of-service` taint that the target Pod does not tolerate, so volume detach fencing is explicit. Before using force policies, confirm the node is powered off or otherwise isolated; deleting the Node object is treated as that operational assertion.

#### Pod annotations

Set `spec.podAnnotations` on the Tenant to configure the Pods in every Pool.
For example, on CRI-O nodes that allow the following annotation, CRI-O can skip
recursive SELinux relabeling when the root of a mounted volume already has the
expected label. This can reduce container creation time on volumes with many files.

```yaml
spec:
  podAnnotations:
    io.kubernetes.cri-o.TrySkipVolumeSELinuxLabel: "true"
```

If you previously patched a pool StatefulSet by hand, copy the annotation's
current key and string value into `spec.podAnnotations` on the Tenant. The
Operator adopts a matching value without changing that pool's Pod template.
Manage subsequent changes and removals on the Tenant, including removal of the
last entry. Other annotations added directly to the template remain in place.

Pod replacement follows the StatefulSet's update strategy. Removing a key still
shared with a previous writer uses a separate update. If the same Tenant change
also updates the image or another Pod template field, the affected StatefulSet
can receive two template revisions.

#### Readiness probe timing

Set `spec.readinessProbe` to configure the readiness probe on every RustFS
container in the Tenant. Each field is optional; omitted fields use the defaults
below.

| Field | Default | Minimum | Meaning |
| --- | --- | --- | --- |
| `initialDelaySeconds` | `0` | `0` | Delay before readiness checks begin. |
| `timeoutSeconds` | `5` | `1` | Time Kubernetes allows for each probe response. |
| `periodSeconds` | `10` | `1` | Interval between readiness checks. |
| `failureThreshold` | `3` | `1` | Consecutive failures required to mark the container unready. |
| `successThreshold` | `1` | `1` | Consecutive successes required to become ready after a failure. |

```yaml
spec:
  readinessProbe:
    initialDelaySeconds: 0
    timeoutSeconds: 5
    periodSeconds: 10
    failureThreshold: 3
    successThreshold: 1
```

The Operator selects the probe handler from the Tenant TLS configuration.
HTTP/HTTPS readiness probes use `/health/ready` on port `9000`. mTLS readiness
uses the existing authenticated exec probe or configured TCP probe. The five
timing fields apply to each readiness handler. The mTLS exec command retains
its separate two-second curl timeout. Startup and liveness retain their existing
HTTP or TCP handlers. Kubernetes stops routing Service traffic to a Pod when it
becomes unready; a readiness failure alone does not restart its container.

The five-second default gives distributed health checks more time to respond
during a peer failure. It is the Kubernetes probe timeout, not an upper bound on
the RustFS server's entire readiness handler. Choose timing values using measured
probe durations during normal operation and node failures, alongside the required
failure detection time. A successful readiness check reports the server's readiness
decision; verify S3 reads and writes separately when testing availability.

Apply the updated Tenant CRD before using these fields or upgrading the Operator,
following [the upgrade instructions](#4-install-the-operator). Helm does not
upgrade an installed CRD from a chart's `crds/` directory.

For existing Tenants that omit `readinessProbe`, upgrading changes the generated
readiness timeout from Kubernetes' previous effective default of `1` second to
`5` seconds. This changes the StatefulSet Pod template. When
`spec.serviceAccountName` is omitted, the Operator enforces `RollingUpdate` with
`rollingUpdate.partition: 0` as part of its default ServiceAccount token
protection, so eligible Pods are replaced automatically. With an explicit custom
ServiceAccount, the Operator preserves the existing StatefulSet update strategy:
`RollingUpdate` updates eligible Pods, `rollingUpdate.partition` limits which
ordinals are updated, and `OnDelete` applies the new template when Pods are
manually replaced. Plan the update according to the cluster's available quorum.
Set `spec.readinessProbe.timeoutSeconds: 1` explicitly if the deployment requires
the previous timeout.

Keep the desired settings in the Tenant resource. Reconciliation restores them
after a manual StatefulSet probe change. Removing an override restores that
field's default and can also change the Pod template.

#### Pod disruption budgets

The Operator creates one PodDisruptionBudget per pool, named after the pool StatefulSet and selecting the pool Pods. `minAvailable` is the pool's server count minus the number of servers that can be unavailable at once while every erasure set keeps write quorum for the `STANDARD` storage class. It is computed from the drive placement RustFS reports through the admin API:

- an erasure set of `d` drives with standard parity `p` keeps write quorum while `d - p` drives are online, or `d - p + 1` when data and parity drives are equal;
- a server that holds `k` drives of one set takes `k` drives down with it, so the set tolerates `floor(spare drives / k)` unavailable servers;
- the smallest value across the pool's sets is used;
- `p` is the standard parity RustFS reports. When pools resolve different parities, RustFS reports none and every set uses the automatic parity for its size, as RustFS does.

Offline drives count against the allowance, because a Pod stays Ready while some of its drives are offline. When offline drives use up the allowance, `minAvailable` equals the server count and no Pod of the pool can be evicted until the drives are back. The Operator re-reads the layout every 60 seconds while drives are offline. If RustFS cannot report the layout, existing budgets are set to the server count in the same way.

The budgets cover objects written with the `STANDARD` storage class at its current parity. Objects written with `REDUCED_REDUNDANCY` (EC:1 by default) or with a lower standard parity before a configuration change can become unreadable while a drain keeps the pool at `minAvailable`.

Pools that cannot lose a server without losing write quorum, such as single-server pools or two-server pools, get no PodDisruptionBudget. Budgets are created and updated only while every pool is rolled out, ready, and not decommissioning. A node drain stops when evicting the next Pod would go below `minAvailable`.

The Operator only changes and deletes budgets that the Tenant owns. If a PodDisruptionBudget with the same name already exists without the Tenant as its owner, the Operator leaves it unchanged and records a `PodDisruptionBudgetConflict` warning event. Set `spec.disablePodDisruptionBudget: true` to delete the operator-created budgets.

Upgrading an Operator release without PodDisruptionBudget support:

1. Apply the [CRDs from the target release](../deploy/rustfs-operator/README.md#upgrading) so the API server accepts `spec.disablePodDisruptionBudget`.
2. To keep managing budgets yourself, set `spec.disablePodDisruptionBudget: true` on those Tenants. To use Operator-managed budgets, remove your own PodDisruptionBudgets that select the same pool Pods. Kubernetes rejects evictions when more than one budget selects a Pod.
3. Upgrade the chart to grant the ClusterRole its `policy/poddisruptionbudgets` permissions and start the new Operator.

### 7.5 TLS

Tenant TLS is configured under `spec.tls`.

Important fields:

| Field | Purpose |
|-------|---------|
| `mode` | `disabled` or `certManager` for current usable configurations. `external` is reserved and currently blocks reconciliation. |
| `mountPath` | TLS mount path. Defaults to `/var/run/rustfs/tls`. |
| `rotationStrategy` | `Rollout` is supported. `HotReload` is accepted by the CRD but currently blocks reconciliation. |
| `enableInternodeHttps` | Use HTTPS for RustFS peer communication. |
| `requireSanMatch` | Require generated DNS names to match certificate SANs. Defaults to `true`. |
| `certManager` | Backward-compatible single certificate settings. `secretName` is required for `mode: certManager` when `certificates` is empty. |
| `certificates` | Multiple server certificate entries rendered into the RustFS TLS directory for SNI. Exactly one entry must set `default: true`; non-default entries must set `hosts`. |
| `caTrust` | Process-wide RustFS trust settings. This controls `ca.crt`, `client_ca.crt`, `RUSTFS_TRUST_SYSTEM_CA`, and server mTLS; it is not selected per SNI host. |

For cert-manager managed certificates:

```yaml
spec:
  tls:
    mode: certManager
    rotationStrategy: Rollout
    enableInternodeHttps: true
    certManager:
      manageCertificate: true
      secretName: rustfs-a-server-tls
      issuerRef:
        group: cert-manager.io
        kind: Issuer
        name: rustfs-issuer
      includeGeneratedDnsNames: true
```

When `manageCertificate: true`, `issuerRef` is also required. The operator creates or reconciles the cert-manager `Certificate`, waits for the referenced Secret, validates `tls.crt` and `tls.key`, and uses `ca.crt` unless another CA trust source is configured.
For the backward-compatible single-certificate form, omitted `includeGeneratedDnsNames` behaves as `true`.

For separate public and internal certificates:

```yaml
spec:
  tls:
    mode: certManager
    rotationStrategy: Rollout
    enableInternodeHttps: true
    caTrust:
      source: CertificateSecretCa
    certificates:
      - name: internal
        default: true
        hosts:
          - rustfs.internal.example.local
        certManager:
          manageCertificate: true
          secretName: rustfs-internal-tls
          issuerRef:
            group: cert-manager.io
            kind: Issuer
            name: private-ca
          includeGeneratedDnsNames: true
      - name: public
        hosts:
          - s3.example.com
        certManager:
          manageCertificate: true
          secretName: rustfs-public-tls
          issuerRef:
            group: cert-manager.io
            kind: ClusterIssuer
            name: letsencrypt-prod
          includeGeneratedDnsNames: false
```

The default certificate is projected to `rustfs_cert.pem` and `rustfs_key.pem` at `mountPath`, so RustFS can use it as the fallback certificate and for internode HTTPS. Each `hosts` value is projected as a RustFS SNI directory, for example `s3.example.com/rustfs_cert.pem` and `s3.example.com/rustfs_key.pem`.
When `certificates` is set, omitted `includeGeneratedDnsNames` is treated as `true` only on the `default: true` certificate. Non-default entries include only `hosts` and `certManager.dnsNames` unless they explicitly set `includeGeneratedDnsNames: true`.
When `enableInternodeHttps: true`, the default managed certificate must cover the RustFS peer DNS names used by the operator and `RUSTFS_VOLUMES`. Keep `includeGeneratedDnsNames` enabled, or list the required names explicitly in `hosts` or `certManager.dnsNames`. Clusters with a custom Kubernetes DNS domain should set the Helm chart `clusterDomain`; required names then use `.svc.<clusterDomain>`. External certificates must cover the headless Service FQDN (`<tenant>-hl.<namespace>.svc.<clusterDomain>`) and pod FQDNs; a wildcard such as `*.<tenant>-hl.<namespace>.svc.<clusterDomain>` covers the generated pod FQDNs.
When `caTrust.clientCaSecretRef` is configured (mTLS enabled):
- The operator sets `RUSTFS_SERVER_MTLS_ENABLE=true` on the RustFS container and uses `https://` for all peer URLs in `RUSTFS_VOLUMES`. Because RustFS serves both S3 API and internode RPC traffic on port `9000`, all TLS connections to `:9000` (both client-to-Pod and Pod-to-Pod) must present a client certificate trusted by `client_ca.crt`.
- The default certificate's `tls.crt` and `tls.key` are projected to both `rustfs_cert.pem`/`rustfs_key.pem` and `client_cert.pem`/`client_key.pem` in `mountPath`, `clientCaSecretRef` is projected to `client_ca.crt`, and the operator uses the default certificate as its client identity for admin and STS calls.
- When `manageCertificate: true` and `certManager.usages` is omitted, the operator requests `usages: ["server auth", "client auth"]` on the default `Certificate`, and verifies that the issued default certificate chains to `clientCaSecretRef` with client-authentication usage before reporting TLS Ready.
- The default readiness mode (`TENANT_MTLS_READINESS_PROBE=curl` or `exec`) checks `/health/ready` on the Pod's data listener. It connects to loopback and verifies the certificate for `<tenant>-hl.<namespace>.svc.<clusterDomain>` using the mounted server CA or the image's system roots. Ensure the issuer, certificate SAN, and trust roots support this name before upgrading. Liveness and startup continue to use `tcpSocket` on port `9000`.
- Set `TENANT_MTLS_READINESS_PROBE=rustfs-strict` for a curl-free probe on images whose `rustfs health` supports `--server-name`. The command connects to the Pod’s loopback address and verifies the same headless Service DNS name as the default mode.
- For images with the built-in `rustfs health` subcommand, including distroless images without `curl`, setting `TENANT_MTLS_READINESS_PROBE=rustfs` runs `rustfs health --ready --insecure --timeout 2`. This mode presents a client certificate and skips server certificate verification.
- For older images that lack both commands, setting `TENANT_MTLS_READINESS_PROBE=tcp` (or `tcpSocket`) checks whether port `9000` accepts connections. A successful TCP probe can mark a Pod Ready before TLS or read quorum is available. See [rustfs/rustfs#9256](https://github.com/rustfs/rustfs/issues/9256) and [rustfs/rustfs#10579](https://github.com/rustfs/rustfs/issues/10579).
- Because `rustls` requires client trust anchors to have `basicConstraints: CA:TRUE`, use a `cert-manager` CA `Issuer` (backed by a certificate with `isCA: true`) rather than a direct leaf `selfSigned` `Issuer`.

When `certificates` is set, configure process-wide trust with top-level `caTrust` or the `caTrust` on the `default: true` certificate. The legacy `certManager.caTrust` field is only used by the single-certificate form, and `certManager.caTrust` on non-default entries is rejected.

### 7.6 Logging

Tenant logging is configured under `spec.logging`.

Modes:

| Mode | Purpose |
|------|---------|
| `stdout` | Default and recommended. Kubernetes collects logs from stdout/stderr. |
| `emptyDir` | Temporary local log storage for debugging. Logs are lost on pod restart. |
| `persistent` | PVC-backed logs. Use only with external storage independent of RustFS. |

Do not store RustFS startup logs in RustFS itself. That creates a circular dependency because the storage service is not available during startup.

Example:

```yaml
spec:
  logging:
    mode: stdout
```

### 7.7 Encryption / KMS

Tenant encryption is configured under `spec.encryption`.

Supported backends:

| Backend | Purpose |
|---------|---------|
| `local` | File-based local KMS key directory and local master key. The directory must be absolute, must be in a subdirectory under a RustFS data PVC mount, and the Tenant must have exactly one RustFS server replica across all pools. |
| `vault` | HashiCorp Vault endpoint. Requires a Secret containing `vault-token`. |

Local KMS does not use `kmsSecret`; if you set one, it is ignored. Configure the local master key with `spec.encryption.local.masterKeySecretRef`, which maps to RustFS `RUSTFS_KMS_LOCAL_MASTER_KEY`. By default, Local KMS stores key files under the first data PVC mount, for example `/data/rustfs0/.kms-keys` when `persistence.path` is `/data`. Use Vault KMS for multi-server Tenants. `allowInsecureDevDefaults: true` maps to `RUSTFS_KMS_ALLOW_INSECURE_DEV_DEFAULTS=true` and should only be used for development because RustFS may store Local KMS key material as plaintext-dev-only.

Upgrade note: older operator versions defaulted Local KMS to `/data/kms-keys`, which was not on a data PVC. The operator does not migrate key files automatically. For an existing Local KMS Tenant that still uses the old implicit default, or that explicitly set the legacy path, the operator blocks reconciliation or StatefulSet rollout until you copy any existing key files and `.master-key.salt` into the new PVC-backed directory, keep using the same local master key Secret, then set `spec.encryption.local.keyDirectory` explicitly to that subdirectory.

Local example:

```yaml
apiVersion: v1
kind: Secret
metadata:
  name: rustfs-local-kms
  namespace: storage
type: Opaque
stringData:
  local-master-key: "replace-with-a-strong-local-kms-master-key"
---
apiVersion: rustfs.com/v1alpha1
kind: Tenant
metadata:
  name: rustfs-local
  namespace: storage
spec:
  pools:
    - name: pool-0
      servers: 1
      persistence:
        volumesPerServer: 1
  encryption:
    enabled: true
    backend: local
    local:
      keyDirectory: /data/rustfs0/.kms-keys
      masterKeySecretRef:
        name: rustfs-local-kms
        key: local-master-key
    defaultKeyId: tenant-default
```

Vault example:

```yaml
apiVersion: v1
kind: Secret
metadata:
  name: rustfs-kms
  namespace: storage
type: Opaque
stringData:
  vault-token: "replace-with-vault-token"
---
apiVersion: rustfs.com/v1alpha1
kind: Tenant
metadata:
  name: rustfs-a
  namespace: storage
spec:
  pools:
    - name: pool-0
      servers: 2
      persistence:
        volumesPerServer: 2
  encryption:
    enabled: true
    backend: vault
    vault:
      endpoint: https://vault.example.com:8200
    kmsSecret:
      name: rustfs-kms
    defaultKeyId: tenant-default
```

### 7.8 Bootstrap Provisioning

The operator can create RustFS policies, users, remote tiers, and buckets after the Tenant workload is ready. Configure:

- `spec.credsSecret` for RustFS admin credentials.
- `spec.policies` for canned policies sourced from ConfigMaps.
- `spec.users` for regular users. Each user must have at least one direct policy mapping.
- `spec.tiers` for remote storage tiers that bucket lifecycle transitions move data to.
- `spec.buckets` for buckets, versioning, Object Lock and default retention, canned anonymous access (`Private`, `Download`, `Upload`, `Public`), or a custom bucket policy ConfigMap. Non-private `anonymous` values and `policy` are mutually exclusive. Explicit `anonymous: Private` without `policy` removes a bucket policy previously applied by the Operator; it reports a conflict instead of deleting an unowned live policy. For compatibility, legacy `Private` plus `policy` configurations keep the custom policy. When both fields are omitted, the Operator does not change a live bucket policy and retains its ownership record for a later explicit `Private` transition.

Bucket versioning and Object Lock are declarative but conservative. `versioning: true` enables versioning. `versioning: false` keeps a never-versioned bucket unchanged or requests S3 `Suspended` after versioning has been enabled; omitting the field leaves versioning unmanaged unless Object Lock requires it. `objectLock: true` enables Object Lock after versioning is enabled. Object Lock cannot be disabled, and the Operator refuses `objectLock: false` or versioning suspension when the live bucket has Object Lock enabled. `objectLockConfiguration` manages the default retention rule: omit `state` for `Present`, specify `mode: Governance` or `Compliance` with `days`, or use `state: Absent` without `mode` and `days` to remove only the default rule. Omitting the entire field leaves a live default-retention rule unmanaged. The Operator adopts an identical live rule, but does not replace or remove a different rule unless its hash matches the last configuration recorded in status. Default retention applies to new object versions; it does not retroactively lock existing versions.

Bucket default encryption is declared with `encryption`. `mode: SSE-S3` stores S3 `AES256` and requires an SSE-S3 key for RustFS: either `spec.encryption.enabled` on the Tenant, or `RUSTFS_SSE_S3_MASTER_KEY` in `spec.env`, a base64-encoded 32-byte key set by value or from a Secret key, which the Operator validates before applying the bucket default. `mode: SSE-KMS` stores `aws:kms`, requires `spec.encryption.enabled`, and uses `kmsKeyId` or, when it is omitted, the Tenant `spec.encryption.defaultKeyId`; changing either key re-applies an owned configuration. Default encryption applies to objects written after it is set; it does not re-encrypt existing objects. `state: Absent` without `mode` and `kmsKeyId` removes the configuration. The Operator adopts a matching live configuration, but never replaces or removes a different one unless its hash matches the configuration last recorded in `status.provisioning.buckets`. Omitting `encryption` performs no encryption API calls and leaves the live configuration untouched.

Each bucket may also declare `lifecycle.state: Present` with one or more S3 lifecycle rules. The current schema supports expiration after a positive number of days, aborting incomplete multipart uploads after a positive number of days, `transition` of current versions after zero or more days, and `noncurrentVersionTransition` of noncurrent versions after zero or more days; every rule has a unique ID, an `Enabled` or `Disabled` status, and an explicit prefix filter (use `prefix: ""` for all objects). `lifecycle.state: Absent` requests deletion and cannot include rules. The Operator adopts an identical live configuration, but never replaces or deletes a different configuration without a matching ownership hash in `status.provisioning.buckets`. Omitting `lifecycle` performs no lifecycle API calls and leaves the live configuration untouched.

Transition actions move data to a remote tier. `storageClass` is a tier name: a tier declared in `spec.tiers`, or one registered in RustFS by other means (for example with `rc ilm tier add`). Tier names use only uppercase ASCII letters, digits, `_`, and `-`, and `STANDARD` and `REDUCED_REDUNDANCY` are reserved. Before applying a lifecycle with transition actions the Operator checks that every referenced tier exists; while one is missing, the bucket stays `Pending` with a message naming the tier and the Operator retries, so the tier can be registered after the rule is added. A referenced tier declared in `spec.tiers` must also be `Ready`: while it is pending the bucket stays `Pending`, and when it has failed, for example with `TierConflict`, the bucket fails with a message naming the tier.

`spec.tiers` registers S3-compatible remote tiers (`type: S3`, `RustFS`, or `MinIO`). Tiers are reconciled before buckets, so a lifecycle rule can reference a tier declared in the same Tenant. Each tier sets the remote `endpoint` and `bucket`, an optional `prefix` and `region`, and `credsSecret`, a Secret in the Tenant namespace with `accesskey` and `secretkey`, each at least 8 characters. RustFS does not return a tier's secret key, so the Operator records the Secret's `resourceVersion` in `status.provisioning.tiers` and updates the tier credentials when the Secret changes, when `credsSecret` points to another Secret, or when the access key listed by RustFS differs from the Secret. RustFS cannot change the type, endpoint, bucket, prefix, or region of a registered tier: a live tier with the same name and different settings is reported as `TierConflict` and left untouched, while one with matching settings is adopted. RustFS refuses to register a tier whose remote prefix already holds objects; set `force: true` only when that prefix belongs to this Tenant, for example after a restore. Tiers removed from the spec are retained in RustFS.

```yaml
apiVersion: v1
kind: Secret
metadata:
  name: cold-tier
  namespace: storage
type: Opaque
stringData:
  accesskey: <remote access key>
  secretkey: <remote secret key>
---
apiVersion: rustfs.com/v1alpha1
kind: Tenant
metadata:
  name: rustfs-a
  namespace: storage
spec:
  # credsSecret and pools as in the full example below
  tiers:
    - name: COLD
      type: S3
      endpoint: https://s3.example.com
      bucket: rustfs-cold
      prefix: rustfs-a/
      credsSecret:
        name: cold-tier
  buckets:
    - name: app-data
      lifecycle:
        state: Present
        rules:
          - id: to-cold
            status: Enabled
            filter:
              prefix: ""
            transition:
              days: 7
              storageClass: COLD
```

Transient Kubernetes and RustFS admin/S3 failures (timeouts, 429, 5xx, connection errors, TLS not ready) leave provisioning items `Pending` and requeue instead of marking the Tenant `Failed`. Permanent 4xx configuration errors still fail and wait for a spec or object change.

ConfigMaps, user Secrets, and tier Secrets must live in the Tenant namespace. The Operator indexes references from Tenant specs, so creating or updating a referenced object enqueues every referencing Tenant without requiring or mutating labels or requiring write access to that object.

Policy documents are parsed by RustFS. Use S3 ARN resource patterns such as `arn:aws:s3:::bucket` and `arn:aws:s3:::bucket/*`; for all buckets, use `arn:aws:s3:::*`. A bare `Resource: "*"` is not accepted by RustFS policy parsing.

A new canned policy is created only when its name was absent from the initial inventory. Updates require the revision of the document that passed the ownership check. The Operator records a successful write only after the returned revision and the live policy document both match. A concurrent change leaves the previous ownership record intact. The Operator saves the original request ID, caller, policy name, payload hash and update condition in `status.provisioning.policies[].pending` before writing. If a node already shows the new document while another node has yet to acknowledge it, the Operator replays that exact request before reporting Ready.

For each `spec.users[]` entry, set `credsSecret.name` to select a user credentials Secret in the Tenant namespace. If `credsSecret` is omitted, the operator reads a Secret with the same name as `user.name`, preserving the behavior of older manifests. An explicit reference is authoritative and does not fall back to the same-name Secret when it is invalid or missing. Each resolved Secret name must be unique within the Tenant; the API rejects duplicate references, and reconciliation also blocks them when an older installed CRD does not enforce the validation. Distinct Secrets must also contain distinct `accesskey` values. Reconciliation validates all user credentials before modifying any RustFS user and rejects every colliding entry.

The Secret must contain `accesskey` and `secretkey`, or the MinIO-compatible keys `CONSOLE_ACCESS_KEY` and `CONSOLE_SECRET_KEY`. If both key formats are present, their values must match. `user.name` remains the declarative and status identity; the Secret's `accesskey` is the actual RustFS user. User access keys must be at least 8 characters and must not contain whitespace, `=`, or `,`; user secret keys must be at least 8 characters. Secret selection and event routing both come from the Tenant spec; no Tenant label is required on the Secret.

Upgrade the Tenant CRD before upgrading the Operator. The Operator keeps the confirmed RustFS user revision in `status.provisioning.users[].ownership.principalEtag` after creation and credential rotation. A missing revision, a missing managed user, or a user recreated with the same access key causes `UserOwnershipConflict`. A pending direct policy change also needs its original write acknowledgement, even if the current node already lists the desired policies. An older Ready or Retained status and matching Secret metadata alone cannot prove ownership. To migrate an unverified account, provision a new user entry and unique access key, then switch clients after the new user is Ready.

Updating a user Secret's `secretkey`, or changing `credsSecret.name` to another Secret with the same `accesskey`, rotates that RustFS user's credential. The `accesskey` is immutable after the first successful reconciliation; use a new user entry and Secret when it must change, then migrate clients before removing the old entry.

```yaml
apiVersion: v1
kind: ConfigMap
metadata:
  name: app-policy
  namespace: storage
data:
  policy.json: |
    {
      "Version": "2012-10-17",
      "Statement": [
        {
          "Effect": "Allow",
          "Action": ["s3:ListBucket", "s3:GetObject", "s3:PutObject", "s3:DeleteObject"],
          "Resource": ["arn:aws:s3:::app-data", "arn:aws:s3:::app-data/*"]
        }
      ]
    }
---
apiVersion: v1
kind: Secret
metadata:
  name: rustfs-user-app-user
  namespace: storage
type: Opaque
stringData:
  accesskey: appuser01
  secretkey: appuser01secret
---
apiVersion: v1
kind: Secret
metadata:
  name: rustfs-sse-s3
  namespace: storage
stringData:
  # openssl rand -base64 32
  master-key: REPLACE_WITH_BASE64_32_BYTE_KEY
---
apiVersion: rustfs.com/v1alpha1
kind: Tenant
metadata:
  name: rustfs-a
  namespace: storage
spec:
  credsSecret:
    name: rustfs-admin-creds
  pools:
    - name: pool-0
      servers: 1
      persistence:
        volumesPerServer: 4
  env:
    - name: RUSTFS_SSE_S3_MASTER_KEY
      valueFrom:
        secretKeyRef:
          name: rustfs-sse-s3
          key: master-key
  policies:
    - name: app-readwrite
      document:
        configMapKeyRef:
          name: app-policy
          key: policy.json
  users:
    - name: app-user
      credsSecret:
        name: rustfs-user-app-user
      policies:
        - app-readwrite
  buckets:
    - name: app-data
      versioning: true
      objectLock: true
      objectLockConfiguration:
        mode: Compliance
        days: 30
      encryption:
        mode: SSE-S3
      anonymous: Download
      lifecycle:
        state: Present
        rules:
          - id: expire-old-logs
            status: Enabled
            filter:
              prefix: logs/
            expiration:
              days: 30
          - id: cleanup-incomplete-uploads
            status: Enabled
            filter:
              prefix: ""
            abortIncompleteMultipartUpload:
              daysAfterInitiation: 1
```

Deletion behavior is conservative: provisioned resources are retained when removed from the Tenant spec.

This operator provisions those objects onto the Tenant's RustFS cluster. A separate data-plane operator is out of scope.

### 7.9 Pool Lifecycle

`spec.poolLifecycle` controls explicit pool lifecycle requests. The current PVC retention policy is `Retain`.

Example decommission request:

```yaml
spec:
  poolLifecycle:
    pvcRetentionPolicy: Retain
    decommissionRequests:
      - poolName: pool-old
        requestId: decommission-pool-old-20250623
        action: Start
        reason: "capacity migrated to pool-new"
```

Apply the updated Tenant CRD before upgrading the controller. Decommission requests use the target pool's ordinal-zero Pod through the headless service on management port 9001. Allow this traffic and ensure the tenant certificate covers the Pod DNS name when TLS is enabled.

Keep the same `requestId` for retries. The controller persists the V5 request ID and pool revision in `status.pools[].decommission.binding` before submitting a change. Wait for `binding.runName` before requesting cancellation. A missing binding on a previously submitted operation, a changed pool or caller identity, or an unconfirmed run blocks automatic recovery. Check RustFS and the recorded status before issuing a new request. Never edit the binding to force cleanup.

Before deleting a StatefulSet the controller checks the completed run and its ETag again, then requires the recorded StatefulSet UID and a fresh Kubernetes resource version. PVCs are retained. A rejected request needs operator review before a new request ID is issued.

Use pool lifecycle operations carefully. Keep a backup and verify RustFS-level decommission behavior before removing capacity.

## 8. Operator Console

The Helm chart enables the Operator Console by default with `console.enabled=true`.

Recommended same-origin deployment:

```yaml
console:
  enabled: true
  ingress:
    enabled: true
    className: nginx
    hosts:
      - host: console.example.com
```

The unified operator image serves both `/` and `/api/v1` from the Console service. No backend CORS configuration is needed for this mode. The reverse proxy must preserve the public Host/authority; if it rewrites the Host, add the public Console origin to `CORS_ALLOWED_ORIGINS` so logout origin checks succeed.

Console login uses a Kubernetes ServiceAccount bearer token. For the chart-managed Console ServiceAccount:

```bash
kubectl -n rustfs-system create token rustfs-operator-console --duration=24h
```

Paste the token into the login form. The Console keeps the encrypted token in process and places only a random session ID in the browser cookie. Logging out removes that session immediately; restarting or upgrading the Console invalidates all existing sessions.
If your Helm release uses a custom namespace or `console.serviceAccount.name`,
use the command printed in the Helm install notes.

For local port-forward testing:

```bash
kubectl -n rustfs-system port-forward svc/rustfs-operator-console 19090:9090
```

Open `http://127.0.0.1:19090`.

## 9. Operator STS

The operator STS endpoint lets a Kubernetes workload exchange a projected ServiceAccount token for temporary RustFS credentials, authorized by a `PolicyBinding`.

STS route:

```text
POST /sts/{tenantNamespace}/{tenantName}
```

Create a `PolicyBinding` in the target Tenant namespace:

```yaml
apiVersion: sts.rustfs.com/v1alpha1
kind: PolicyBinding
metadata:
  name: reports-readonly
  namespace: storage
spec:
  application:
    namespace: reports
    serviceaccount: reports-api
  policies:
    - readonly
```

The workload ServiceAccount token audience must match `sts.audience`, which defaults to `sts.rustfs.com`.

```yaml
volumes:
  - name: rustfs-sts-token
    projected:
      sources:
        - serviceAccountToken:
            path: token
            audience: sts.rustfs.com
            expirationSeconds: 3600
```

Call STS from the workload:

```bash
TOKEN="$(cat /var/run/secrets/rustfs-sts/token)"

curl -sS -X POST \
  --cacert /var/run/secrets/rustfs-sts-ca/ca.crt \
  "https://rustfs-operator-sts.rustfs-system.svc:4223/sts/storage/rustfs-a" \
  -H "Content-Type: application/x-www-form-urlencoded" \
  --data-urlencode "Version=2011-06-15" \
  --data-urlencode "Action=AssumeRoleWithWebIdentity" \
  --data-urlencode "WebIdentityToken=${TOKEN}" \
  --data-urlencode "DurationSeconds=3600"
```

Current STS constraints:

- STS only issues credentials for TLS-enabled Tenants.
- Operator STS uses the explicit Tenant route with both namespace and name.
- The `PolicyBinding` must reference at least one policy.
- Every policy referenced by the matched `PolicyBinding` must resolve to a valid RustFS policy document.
- Caller-supplied `Policy` request parameters are rejected; issued credentials use the matched `PolicyBinding` policies.
- Tenants requiring client certificates for upstream Tenant calls are rejected by Operator STS.
- Tenants in namespaces outside `discovery.resourceNamespaces` are rejected with HTTP 403 `TenantNamespaceNotAllowed` before credential or TLS Secrets are read.

## 10. Monitoring and Status

Check Tenant status:

```bash
kubectl get tenant -A
kubectl describe tenant -n <namespace> <tenant>
```

The operator reports `status.currentState` values such as:

- `Ready`
- `Reconciling`
- `Blocked`
- `Degraded`
- `NotReady`
- `Unknown`

Important conditions include:

- `Ready`
- `Reconciling`
- `Degraded`
- `SpecValid`
- `CredentialsReady`
- `OidcTrustReady`
- `KmsReady`
- `TlsReady`
- `PoolsReady`
- `WorkloadsReady`
- `ProvisioningReady`

Check chart-managed observability:

```bash
kubectl -n rustfs-system port-forward svc/rustfs-operator-metrics 18080:8080
curl http://127.0.0.1:18080/healthz
curl http://127.0.0.1:18080/readyz
curl http://127.0.0.1:18080/metrics
```

The fixed-cardinality `rustfs_operator_unauthenticated_requests_total{endpoint,outcome}` counter
covers all STS and Console login requests. Use the following query to monitor aggregate endpoint
QPS across replicas; `outcome` is `success`, `error`, or `rejected`:

```promql
sum by (endpoint) (rate(rustfs_operator_unauthenticated_requests_total[5m]))
```

Enable Prometheus Operator integration:

```yaml
operator:
  serviceMonitor:
    enabled: true
  prometheusRule:
    enabled: true
```

## 11. Operations

### Change RustFS Image

```yaml
spec:
  image: rustfs/rustfs:v1.0.0
```

The operator reconciles StatefulSets and reports rollout status in Tenant conditions and pool status.

### Change Storage Capacity

Do not change an existing pool's `volumeClaimTemplate` storage request, access modes, or StorageClass in place; the StatefulSet template is immutable. To add capacity, add a new pool when appropriate and follow RustFS decommission and migration procedures.

### Restart Tenant Pods

Use Kubernetes primitives:

```bash
kubectl rollout restart statefulset -n <namespace> -l rustfs.tenant=<tenant>
kubectl rollout status statefulset -n <namespace> -l rustfs.tenant=<tenant>
```

### Rotate Admin Credentials

Update the referenced Secret and restart Tenant StatefulSets so pods consume the new Secret values:

```bash
kubectl create secret generic rustfs-admin-creds \
  -n <namespace> \
  --from-literal=accesskey=<new-access-key> \
  --from-literal=secretkey=<new-secret-key> \
  --dry-run=client -o yaml | kubectl apply -f -

kubectl rollout restart statefulset -n <namespace> -l rustfs.tenant=<tenant>
```

## 12. Troubleshooting

### Tenant is Blocked

```bash
kubectl describe tenant -n <namespace> <tenant>
kubectl get events -n <namespace> --sort-by=.lastTimestamp
kubectl logs -n rustfs-system \
  -l app.kubernetes.io/name=rustfs-operator,app.kubernetes.io/component=operator
```

Common blocked reasons:

| Reason | Check |
|--------|-------|
| `InvalidTenantName` | Tenant name length and DNS-1035 format. |
| `InvalidPoolSpec` | Pool count, total volume count, pool name, and immutable fields. |
| `CredentialSecretNotFound` | Secret exists in the Tenant namespace. |
| `CredentialSecretMissingKey` | Secret contains `accesskey` and `secretkey`. |
| `CredentialSecretInvalidEncoding` | Both credential values are valid UTF-8 without NUL bytes. |
| `CredentialSecretTooShort` | Both credential values are at least 8 UTF-8 bytes after trimming. |
| `KmsSecretNotFound` / `KmsSecretMissingKey` | KMS Secret exists and contains required keys, such as Vault `vault-token` or the Local KMS `masterKeySecretRef.key`. |
| `CertManagerCrdMissing` / `CertManagerIssuerNotFound` | cert-manager is installed and the issuer exists. |
| `InvalidWorkloadSecurityProfile` | Fix the seccomp or AppArmor profile type and its `localhostProfile` pairing. |
| `WorkloadSecurityIncompatible` | Upgrade a known legacy image or use a compatible `Localhost` profile. For an unverifiable reference, pin a verified release tag or set `operator.rustfs.com/runtime-default-image-ack` to the exact effective image reference after verification; prefer a digest. |
| `StatefulSetUpdateValidationFailed` | An immutable StatefulSet or pool-shape field was changed. |
| `ProvisioningFailed` | Check `status.provisioning`, policy ConfigMaps, user Secrets, and RustFS admin credentials. |

### Pods are not Ready

```bash
kubectl get pods -n <namespace> -l rustfs.tenant=<tenant>
kubectl describe pod -n <namespace> -l rustfs.tenant=<tenant>
kubectl logs -n <namespace> -l rustfs.tenant=<tenant>
```

Check PVC binding, StorageClass availability, image pull errors, node selectors, tolerations, and resource requests.

### Distinct physical disks

RustFS requires each local erasure endpoint to map to a distinct physical disk. The Operator only
creates one PVC per `volumesPerServer` entry; if several PVCs land on the same node disk, the
server exits with `local erasure endpoints must use distinct physical disks`. That is a storage
topology / StorageClass issue, not an Operator provisioning bug. Fix the volume placement, or use
a StorageClass that provisions independent disks. `RUSTFS_UNSAFE_BYPASS_DISK_CHECK=true` is a
RustFS data-plane escape hatch and is not applied by the Operator.

### S3 API is not reachable

Verify the Tenant S3 service and endpoints:

```bash
kubectl get svc,endpoints -n <namespace> <tenant>-io
kubectl port-forward -n <namespace> svc/<tenant>-io 9000:9000
```

### Console login fails

For the Operator Console, verify the ServiceAccount token and Console logs:

```bash
kubectl -n rustfs-system create token rustfs-operator-console --duration=24h
kubectl logs -n rustfs-system \
  -l app.kubernetes.io/name=rustfs-operator,app.kubernetes.io/component=console
```

For the RustFS Tenant Console, use the Tenant admin credentials from `spec.credsSecret` or configured RustFS environment variables.

## 13. Best Practices

- Use `spec.credsSecret` or an external secret manager for production credentials.
- Enable Kubernetes Secret encryption at rest.
- Use one StorageClass performance class within a Tenant unless you have a deliberate RustFS layout reason.
- Do not model hot/warm/cold tiers as pools inside one Tenant.
- Use separate Tenants for separate clusters, administrative boundaries, or performance isolation.
- Keep the Operator Console on HTTPS in production.
- Keep `console.replicas=1`; Console restarts and upgrades intentionally require users to sign in again.
- Use `ServiceMonitor` and `PrometheusRule` only when Prometheus Operator is installed.
- Keep Tenant examples under version control, but never commit raw Secret values.
- Check `status.conditions` before debugging lower-level StatefulSets.

## 13.1 COSI `preferredAccessKey`

When using the RustFS COSI driver (`rustfs.objectstorage.k8s.io`):

- Prefer omitting `preferredAccessKey` so each `BucketAccess` gets a unique account id derived from the COSI grant name (`ba-<UID>`), matching Ceph COSI isolation.
- If you set `preferredAccessKey` (or `accessKey`), the value must be unique per `BucketAccess`. Reusing the same key across claims is rejected with `AlreadyExists` so credentials are never rotated out from under another workload.
- The driver reuses a generated policy only if its document matches the grant. A different policy with the same generated name causes a conflict and remains untouched. The driver saves the create request before submitting it. Retried grants and revocations use the saved request IDs to confirm publication across nodes.
- Grant retries for the same `BucketAccess` are idempotent and return the same secret; the driver does not overwrite an existing user's secret key.

## 13.2 Deploying the COSI driver

The RustFS COSI driver ships in the same operator image (`./rustfs-cosi-driver`) but is not
deployed by default. It requires the upstream
[COSI CRDs and controller](https://github.com/kubernetes-sigs/container-object-storage-interface)
(API version `objectstorage.k8s.io/v1alpha1`) to already be installed in the cluster; the chart's
`cosiDriver.sidecar.image.tag` defaults to the matching sidecar release, `v0.2.2`.

Both the RustFS driver Deployment and the upstream controller/sidecar images are plain
non-privileged containers with no `hostNetwork`, `hostPath`, or fixed-UID requirement in their
Kubernetes manifests (the upstream images declare a non-root user only in their Dockerfile, not
the pod spec, so an platform-assigned UID applies cleanly). The only platform-specific step is
enabling this chart's existing `openshift.enabled` flag, which already governs every other
Deployment in this chart the same way. This is verified by manifest/Dockerfile inspection of the
pinned upstream versions, not a live OpenShift smoke test — validate in a scratch project before
relying on it in production.

### Vanilla Kubernetes

1. Install the upstream COSI CRDs and controller (once per cluster):

   ```bash
   kubectl apply -k "github.com/kubernetes-sigs/container-object-storage-interface?ref=v0.2.2"
   ```

   This also creates the controller's own `ServiceAccount` in the `default` namespace (an
   upstream kustomize limitation, not specific to this chart).

2. Enable the driver Deployment in the Helm chart:

   ```yaml
   cosiDriver:
     enabled: true
   ```

### OpenShift

1. Install the upstream COSI CRDs and controller, exactly as above — no SCC binding or
   additional `oc adm policy` steps are needed; the controller and sidecar run fine under the
   default `restricted-v2` SCC:

   ```bash
   oc apply -k "github.com/kubernetes-sigs/container-object-storage-interface?ref=v0.2.2"
   ```

2. Enable the driver Deployment alongside this chart's existing OpenShift toggle, so the
   RustFS driver container and the sidecar container it shares a pod with also drop their
   explicit `securityContext`/`runAsUser` and let the SCC assign the pod's UID:

   ```yaml
   openshift:
     enabled: true
   cosiDriver:
     enabled: true
   ```

Either way, this deploys a Deployment with two containers sharing a Unix socket: the RustFS
driver (Identity + Provisioner gRPC) and the upstream `objectstorage-sidecar` container that
watches `BucketClaim`/`BucketAccess` objects. A dedicated `ServiceAccount` and `ClusterRole` are
created covering both containers' Kubernetes API access (`objectstorage.k8s.io` resources for the
sidecar; `Secrets`/`ConfigMaps` for the driver's credential and ownership records). Set
`cosiDriver.rbac.create: false` or `cosiDriver.serviceAccount.create: false` to supply your own.

### Provisioning a bucket

3. Create a `BucketClass` and `BucketAccessClass` with `driverName: rustfs.objectstorage.k8s.io`
   and `authenticationType: Key` (the only mode this driver supports), pointing `endpoint` /
   `objectStoreUserSecretName` / `objectStoreUserSecretNamespace` at a Tenant's S3 endpoint and
   an admin credentials Secret. For a Tenant with split listeners, add the exact S3 `endpoint`
   as a key in `cosiDriver.managementEndpoints` and set its `endpoint` to the management origin.
   The optional `caConfigMap` object with `namespace` and `name` selects a private management CA
   independently of the data CA. IAM grant and revoke require this mapping. Bucket operations use the class endpoint.
   If clients use another S3 endpoint,
   such as a public HTTPS ingress that blocks the admin API, set `publicEndpoint` on the
   `BucketAccessClass`: it is written into the credentials instead of `endpoint`. Then create a `BucketClaim` and a `BucketAccess` referencing it,
   with an explicit `spec.protocol: S3` — `objectstorage-sidecar` v0.2.2 copies this field
   verbatim into the generated credentials and does not implement the CRD's documented
   fallback to the bucket's supported protocols, so an omitted value produces an empty
   protocol. See
   [examples/cosi-bucket-provisioning.yaml](../examples/cosi-bucket-provisioning.yaml) for a
   full walkthrough, including a workload Pod consuming the resulting Secret.
4. Once `BucketAccess.status.accessGranted` is `true`, the Secret named by
   `credentialsSecretName` exists in the `BucketAccess`'s namespace — **not** as flat keys, but
   as a single key, `BucketInfo`, whose value is a JSON document (this is
   `objectstorage-sidecar` v0.2.2's own Secret format, not something the RustFS driver
   controls):

   ```json
   {
     "spec": {
       "bucketName": "<the provisioned S3 bucket name>",
       "authenticationType": "Key",
       "secretS3": {
         "endpoint": "<the BucketAccessClass's publicEndpoint, or endpoint when unset>",
         "region": "<the BucketClass's region parameter>",
         "accessKeyID": "<S3 access key>",
         "accessSecretKey": "<S3 secret key>"
       },
       "protocols": ["S3"]
     }
   }
   ```

   A workload must mount this Secret as a file and parse the JSON — `envFrom.secretRef` does
   not produce usable flat environment variables, since there is only one key. See
   [examples/cosi-bucket-provisioning.yaml](../examples/cosi-bucket-provisioning.yaml) for a
   Pod mounting and reading it.

## 14. Related Documentation

- [Project README](../README.md)
- [Deployment guide](../deploy/README.md)
- [Helm chart README](../deploy/rustfs-operator/README.md)
- [Tenant examples](../examples/README.md)
- [Console frontend README](../console-web/README.md)
