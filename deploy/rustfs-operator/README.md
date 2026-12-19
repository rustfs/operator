# RustFS Operator Helm Chart

Helm chart for deploying the RustFS Kubernetes operator.

## Prerequisites

- Kubernetes v1.30+
- Helm 3.0+

## Installing the Chart

The public Helm repository is [https://operator.rustfs.com](https://operator.rustfs.com).
Published chart versions and package URLs are listed in its
[repository index](https://operator.rustfs.com/index.yaml).

Add the repository and list available versions:

```bash
helm repo add rustfs-operator https://operator.rustfs.com
helm repo update
helm search repo rustfs-operator/rustfs-operator --versions
```

Operator STS TLS is enabled while automatic certificate generation is disabled by default.
Before installing, pre-create `sts-tls` in the release namespace with `tls.crt`, `tls.key`, and
`ca.crt`. For development environments only, opt in to Operator-generated certificates with
`--set sts.tls.auto=true`.

Install the published chart with an explicit version:

```bash
helm install rustfs-operator rustfs-operator/rustfs-operator \
  --version 0.0.9 \
  --namespace rustfs-system \
  --create-namespace
```

The examples pin chart version `0.0.9`. Select another version from
`helm search repo --versions` when installing or upgrading. Inspect that version's
configuration with `helm show values rustfs-operator/rustfs-operator --version 0.0.9`.

The chart publishes the seven bundled RustFS Grafana dashboards as ConfigMaps by
default. It does not install Grafana or Prometheus. A Grafana dashboard sidecar
must watch the ConfigMap namespace and match the configured discovery labels.

### Argo CD

Use the published chart as the Helm source for an Argo CD `Application`:

```yaml
apiVersion: argoproj.io/v1alpha1
kind: Application
metadata:
  name: rustfs-operator
  namespace: argocd
spec:
  project: default
  source:
    repoURL: https://operator.rustfs.com
    chart: rustfs-operator
    targetRevision: "0.0.9"
  destination:
    server: https://kubernetes.default.svc
    namespace: rustfs-system
  syncPolicy:
    syncOptions:
      - CreateNamespace=true
      - ServerSideApply=true
```

Set `metadata.namespace`, `spec.project`, and `spec.destination` for your Argo CD
installation. The AppProject must allow this repository, the destination, and
the chart's cluster-scoped resources, including CRDs and ClusterRoles.
`targetRevision` selects a published chart version. Server-side apply supports
the chart's large CRDs. Prepare `sts-tls` in `rustfs-system` before syncing, as
described above, and supply custom chart settings through `spec.source.helm.valuesObject`.
See the [Argo CD Helm documentation](https://argo-cd.readthedocs.io/en/stable/user-guide/helm/)
for additional configuration.

### Install from a Local Checkout

To install the chart from a checkout of this repository, run from the repository root:

```bash
helm install rustfs-operator deploy/rustfs-operator/ \
  --namespace rustfs-system \
  --create-namespace
```

### OpenShift Installation

Enable the OpenShift profile so the chart omits the fixed Pod and container
security contexts from the Operator, Console, and optional Console frontend
Deployments. OpenShift SecurityContextConstraints (SCC) then assigns values
valid for the installation namespace, matching the MinIO Operator installation
contract:

```bash
helm upgrade --install rustfs-operator deploy/rustfs-operator/ \
  --namespace rustfs-system \
  --create-namespace \
  --set openshift.enabled=true
```

For Tenant workloads, use explicit empty Pool security contexts as shown in
`examples/openshift-tenant.yaml`:

```yaml
spec:
  pools:
    - name: pool-0
      securityContext: {}
      containerSecurityContext: {}
```

The empty objects delegate UID, GID, FSGroup, and container security settings
to the namespace SCC. They are an OpenShift-specific contract; generic
Kubernetes Pod Security admission validates fields but does not assign an
allowed runtime identity. Keep `openshift.enabled=false` and omit the Tenant
fields on generic Kubernetes so the RustFS defaults remain in effect.

This profile provides SCC-compatible manifests but does not by itself imply
OpenShift certification or OperatorHub distribution. Chart-managed Deployments
set `hostUsers: false` when `openshift.enabled=true`, and Tenant workloads do
the same for an explicit empty security-context pair or `spec.hostUsers: false`,
covering the OpenShift `restricted-v3` host-user-namespace control.

The RustFS server image is an independent prerequisite. It must support an
arbitrary SCC-assigned UID: writable image-layer directories, including
`/data` and `/logs`, must be owned by group `0` and grant the group the same
permissions as the owner. Images that keep those directories as
`10001:10001` with mode `0750` are not compatible even after fixed IDs are
removed from the Pod spec. Use a rebuilt or fixed image before applying the
OpenShift Tenant example; the chart cannot repair image filesystem ownership.

The optional split frontend is disabled by default. Its image must also be
verified for arbitrary-UID execution, writable nginx runtime paths, and
unprivileged port binding before setting `console.frontend.enabled=true` on
OpenShift. Omitting its `securityContext` does not make an incompatible nginx
image OpenShift-ready.

## Uninstalling the Chart

To uninstall/delete the `rustfs-operator` deployment:

```bash
helm uninstall rustfs-operator --namespace rustfs-system
```

## Configuration

The following table lists the configurable parameters of the RustFS Operator chart and their default values.

### Grafana Dashboard Configuration

| Parameter | Description | Default |
|-----------|-------------|---------|
| `dashboard.enabled` | Publish the bundled RustFS Grafana dashboards as ConfigMaps | `true` |
| `dashboard.namespace` | Dashboard ConfigMap namespace; empty uses the operator namespace | `""` |
| `dashboard.additionalLabels` | Labels used by a Grafana sidecar to discover dashboard ConfigMaps | `{grafana_dashboard: "1"}` |
| `dashboard.annotations` | Annotations applied to every dashboard ConfigMap | `{}` |
| `dashboard.prometheusRule.enabled` | Create a PrometheusRule with the storage recording rules required by the main dashboard | `false` |
| `dashboard.prometheusRule.labels` | Labels matched by the Prometheus `ruleSelector` | `{}` |
| `dashboard.prometheusRule.annotations` | Annotations applied to the storage PrometheusRule | `{}` |

The bundled dashboards require a Prometheus data source containing RustFS metrics.
The default `grafana_dashboard: "1"` label matches the dashboard sidecar defaults
used by `kube-prometheus-stack`. When a Grafana sidecar only watches its own
namespace, set `dashboard.namespace` to that namespace or configure the sidecar
to search the Operator release namespace. The target namespace must already
exist and the Helm installer must be authorized to create ConfigMaps there.

The main RustFS dashboard (`rustfs.json`) filters by storage cluster and has two
additional requirements:

- **Cluster ID label:** All nodes in a RustFS cluster must share a stable
  `rustfs.cluster.id` resource attribute that is unique to that cluster, and the
  metrics pipeline must expose it as the Prometheus label `rustfs_cluster_id`.
  In the OpenTelemetry Collector's Prometheus exporter, set
  `resource_to_telemetry_conversion.enabled: true`.
- **Recording rules:** Prometheus must load
  [`rustfs-storage.yml`](https://github.com/rustfs/rustfs/blob/7d8ba2031224b3089eeded67a0d5bf4e60069d3e/.docker/observability/prometheus-rules/rustfs-storage.yml).
  The **Storage cluster** dropdown reads from its `rustfs:storage_snapshot:fresh`
  rule. Without that rule, the dropdown can be empty even when Prometheus has
  RustFS metrics. The chart can install these rules, as described below.

Set the cluster ID for every node through the Tenant's `spec.env`:

```yaml
spec:
  env:
    - name: OTEL_RESOURCE_ATTRIBUTES
      value: "rustfs.cluster.id=production-a"
```

See the [upstream configuration guide](https://github.com/rustfs/rustfs/blob/7d8ba2031224b3089eeded67a0d5bf4e60069d3e/docs/operations/storage-metrics.md#configure-the-pipeline)
for the full pipeline configuration.

The chart bundles the recording rules from the same RustFS revision as the
dashboards. With Prometheus Operator, install them as a `PrometheusRule` in the
operator namespace:

```yaml
dashboard:
  prometheusRule:
    enabled: true
```

The rules are independent of `dashboard.enabled`, so they can be installed when the dashboards are managed separately. They are also separate from
`operator.prometheusRule.enabled`, which only creates operator and tenant alerts.

To group the dashboards in a Grafana folder, use the annotation key configured
in the Grafana chart's `sidecar.dashboards.folderAnnotation`. For example, if
that key is `grafana_dashboard_folder` and the dashboard provider has
`foldersFromFilesStructure` enabled, use these Operator chart values:

```yaml
dashboard:
  annotations:
    grafana_dashboard_folder: "RustFS"
```

Disable dashboard ConfigMaps when they are managed separately:

```bash
helm upgrade --install rustfs-operator deploy/rustfs-operator/ \
  --set dashboard.enabled=false
```

### Operator Configuration

| Parameter | Description | Default |
|-----------|-------------|---------|
| `operator.replicas` | Number of operator replicas | `1` |
| `operator.image.repository` | Operator image repository | `docker.io/rustfs/operator` |
| `operator.image.tag` | Operator image tag; empty uses `Chart.appVersion` | `""` |
| `operator.image.pullPolicy` | Image pull policy | `IfNotPresent` |
| `operator.imagePullSecrets` | Image pull secrets | `[]` |
| `operator.leaderElect` | Enable leader election override (`null`/unset for auto by replicas) | `null` |
| `operator.resources.requests.cpu` | CPU resource requests | `100m` |
| `operator.resources.requests.memory` | Memory resource requests | `128Mi` |
| `operator.resources.limits.cpu` | CPU resource limits | `500m` |
| `operator.resources.limits.memory` | Memory resource limits | `512Mi` |
| `operator.metrics.enabled` | Enable operator `/metrics`, `/healthz`, and `/readyz` endpoint | `true` |
| `operator.metrics.port` | Operator observability container port | `8080` |
| `operator.serviceMonitor.enabled` | Create a Prometheus Operator ServiceMonitor | `false` |
| `operator.prometheusRule.enabled` | Create Prometheus alert rules for operator and tenant storage health | `false` |
| `operator.tenantMonitor.enabled` | Poll RustFS tenant storage health and capacity metrics | `true` |
| `operator.tenantMonitor.intervalSeconds` | Tenant storage monitor interval | `300` |
| `operator.bindAddress` | Optional literal IPv4/IPv6 bind address for operator HTTP sockets; empty prefers `::` then `0.0.0.0` | `""` |
| `clusterDomain` | Kubernetes cluster DNS domain used for Tenant peer URLs, generated TLS SANs, and operator STS auto TLS | `cluster.local` |
| `operator.env` | Environment variables | `[{name: RUST_LOG, value: info}]` |
| `operator.nodeSelector` | Node selector for pod placement | `{}` |
| `operator.tolerations` | Tolerations for pod scheduling | `[]` |
| `operator.affinity` | Affinity rules for pod scheduling | `{}` |

Chart-managed environment variables must not be duplicated in `operator.env`. Configure
`OPERATOR_CLUSTER_DOMAIN`, `OPERATOR_NAMESPACE`, `OPERATOR_DISCOVERY_RESOURCE_NAMESPACES` (through
`discovery.resourceNamespaces`), and the chart-managed `OPERATOR_STS_*` settings through their
documented chart values so the Deployment, Service, generated certificate, and RBAC manifests
remain consistent.

### Operator STS Configuration

| Parameter | Description | Default |
|-----------|-------------|---------|
| `sts.enabled` | Enable the operator STS endpoint | `true` |
| `sts.audience` | Kubernetes TokenReview audience expected by the operator STS endpoint | `sts.rustfs.com` |
| `sts.port` | Operator container port for STS | `4223` |
| `sts.tls.enabled` | Serve the operator STS endpoint over TLS | `true` |
| `sts.tls.auto` | Create and rotate an invalid, legacy, or soon-to-expire Operator-managed STS TLS Secret with namespaced write RBAC | `false` |
| `sts.service.type` | Kubernetes Service type for STS | `ClusterIP` |
| `sts.service.port` | Kubernetes Service port for STS | `4223` |

The RustFS operator STS endpoint intentionally uses an explicit Tenant route:

```text
POST /sts/{tenantNamespace}/{tenantName}
```

This differs from MinIO Operator's namespace-only route. A `PolicyBinding` still lives in the Tenant namespace, but the workload must call STS with both the Tenant namespace and the Tenant name.

The STS service is HTTPS by default, and `sts.tls.auto=false` makes externally issued certificates the default ownership model. Pre-create the fixed `sts-tls` Secret in the operator namespace with `tls.crt`, `tls.key`, and `ca.crt`; startup fails with an actionable error when TLS is enabled and that Secret is absent. Update the Secret to rotate the certificate manually, and the operator hot-loads valid replacement material within five minutes while retaining the last valid configuration on refresh failures. In this mode the chart grants only namespaced `get` access to `sts-tls` and no Secret write access.

Set `sts.tls.auto=true` explicitly for development or other deployments that accept an Operator-managed self-signed CA. The operator then creates `sts-tls` when missing and rotates invalid, legacy, or soon-to-expire managed material. Server certificates are valid for one year and rotate 30 days before expiry while retaining the same ten-year CA. The Operator-managed `sts-tls` Secret stores `ca.key` so leaf renewal can reuse the CA without breaking existing client trust; operations must keep this sensitive key within the intended security boundary when replicating or backing up the Secret. The CA is replaced only during legacy-policy migration or when it enters its own 30-day renewal window. Existing legacy Operator-managed Secrets do not contain `ca.key` and are replaced once after upgrade, so refresh every STS client's trusted `ca.crt` as part of that upgrade. Use the CA-expiry metric to plan a coordinated trust update when the ten-year CA approaches expiry. With `rbac.create=true`, the chart creates a namespaced Role in the operator namespace that grants `get` on `sts-tls` whenever STS TLS is enabled; when `sts.tls.auto=true` it also grants namespaced Secret `create` and `update` restricted to `sts-tls`. The ClusterRole keeps all other Secret and ConfigMap access read-only. If `rbac.create=false`, provide an equivalent Role and RoleBinding for the operator ServiceAccount: namespaced Secret `get` restricted to the `sts-tls` resource name, plus namespaced Secret `create` and `update` on `sts-tls` when `sts.tls.auto=true`.

Monitor `rustfs_operator_sts_tls_certificate_expiry_timestamp_seconds` and `rustfs_operator_sts_tls_ca_expiry_timestamp_seconds` and alert before either timestamp is reached.

STS only issues credentials for TLS-enabled Tenants. For Tenant upstream calls, the operator selects the Tenant HTTPS service endpoint and trusts the CA recorded in `status.certificates.tls.caSecretRef`.

When calling an mTLS-enabled Tenant (`caTrust.clientCaSecretRef`), the operator presents the Tenant's default certificate (`status.certificates.tls.serverSecretRef`) as its client certificate identity. If a Tenant requires a client certificate but `serverSecretRef` is unavailable, Operator STS rejects the request with HTTP 400 and `TenantTlsClientCertificateUnsupported`.

Tenants whose namespace is outside `discovery.resourceNamespaces` are rejected with HTTP 403 and `TenantNamespaceNotAllowed` before credential or TLS Secrets are read.

When `operator.serviceMonitor.enabled=true`, the chart creates scrape targets for both the operator observability endpoint and the Console API `/metrics` endpoint.

### Tenant RPC Authentication

Use `spec.rpcSecret` to keep RustFS internode RPC authentication independent from
the administrator credentials in `spec.credsSecret`:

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
  credsSecret:
    name: rustfs-admin-creds
  rpcSecret:
    name: rustfs-rpc-auth
    key: rpc-secret
```

The operator maps the selected Secret key to `RUSTFS_RPC_SECRET` in every RustFS
Pod. Before applying workloads, it verifies that the Secret and selected key
exist and that the value is valid UTF-8, non-blank, contains no NUL bytes, and is
not the RustFS default credential value (`rustfsadmin`). Keep this value stable
while rotating administrator credentials. Secret updates enqueue every Tenant
whose spec references the Secret, including when multiple Tenants share it. A
Secret update does not change the environment of already-running Pods.
Coordinated restart and hot reload are outside this feature. If `spec.rpcSecret`
is omitted, the operator does not set
`RUSTFS_RPC_SECRET`, RustFS resolves it from its own credential configuration,
and the operator does not report `RpcAuthReady` for that unmanaged value.

### Tenant OIDC Custom CA Trust

Use `spec.oidc.extraCaCertSecretRef` when RustFS must trust a private CA for
outbound OIDC connections:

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
```

The key defaults to `ca.crt`. The operator validates the PEM certificates,
mounts the selected key at `/var/run/rustfs/oidc-extra-ca/ca.pem` without a
`subPath`, and sets `RUSTFS_EXTRA_CA_CERT` to that path. Secret updates enqueue
referencing Tenants without forcing a Pod rollout. This feature targets RustFS
GA and later images. This OIDC-only trust is separate from process-wide
`spec.tls.caTrust`.

`OidcTrustReady=True` confirms that the configured Secret key contained a valid
CA bundle during the latest reconciliation. Kubernetes projects Secret updates
to each Pod independently, so the condition does not confirm that every Pod has
observed the same version. For CA rotation, publish both the current and
replacement roots, wait for every Pod to observe the combined bundle, verify
OIDC discovery and login, switch the provider certificate, and remove the old
root only after every Pod trusts the replacement.

### Additional RustFS Files

Use `spec.additionalVolumes` and `spec.additionalVolumeMounts` to provide files
that do not have a dedicated Tenant field. Both fields use the Kubernetes
`Volume` and `VolumeMount` schemas and apply to the RustFS container in every
Pool. For example, the following configuration provides an unmanaged CA bundle
to `RUSTFS_EXTRA_CA_CERT`:

```yaml
spec:
  env:
    - name: RUSTFS_EXTRA_CA_CERT
      value: /etc/rustfs/custom-ca/ca.crt
  additionalVolumes:
    - name: custom-ca
      secret:
        secretName: custom-ca
  additionalVolumeMounts:
    - name: custom-ca
      mountPath: /etc/rustfs/custom-ca
      readOnly: true
```

Every additional mount must reference an additional volume. Volume names and
mount paths must not conflict with operator-managed storage, logging, TLS, or
OIDC mounts. Relative paths, `..` components, equivalent paths, and parent or
child relationships with managed mounts are rejected. Kubernetes validates the
selected volume source and projects Secret and ConfigMap updates. Avoid
`subPath` when projected updates must reach running Pods. Changing either Tenant
field updates the StatefulSet Pod template and starts a rolling update.

### Tenant Provisioning

Tenants can declare RustFS canned policies, regular users, remote tiers, and buckets directly in `spec.policies`, `spec.users`, `spec.tiers`, and `spec.buckets`. Provisioning starts only after the Tenant workload is ready, uses `spec.credsSecret` as the RustFS admin credential source, and reports progress under `status.provisioning`.

User provisioning requires a non-empty direct policy mapping:

```yaml
spec:
  credsSecret:
    name: rustfs-admin-creds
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
      lifecycle:
        state: Present
        rules:
          - id: expire-logs
            status: Enabled
            filter:
              prefix: logs/
            expiration:
              days: 30
```

Policy ConfigMaps, user Secrets, and tier Secrets must live in the Tenant namespace. `users[].credsSecret.name` selects the credentials Secret; when omitted, the operator falls back to a Secret named after `users[].name` for compatibility with existing manifests. Bucket versioning can be enabled or suspended. Object Lock automatically requires enabled versioning and cannot be disabled after activation; `objectLockConfiguration` manages an optional default `Governance` or `Compliance` retention period in days. Omitting the configuration leaves an existing rule unmanaged, while `state: Absent` removes only an operator-owned default rule. `encryption` sets the bucket default encryption (`SSE-S3`, or `SSE-KMS` with an optional `kmsKeyId` when the Tenant enables KMS) with the same ownership rules. Bucket lifecycle supports expiration, incomplete multipart upload cleanup, and transition of current or noncurrent versions to a remote tier registered in RustFS. `spec.tiers` registers such tiers before buckets are reconciled; tier credentials come from `tiers[].credsSecret` and are rotated when the Secret changes, while a live tier with different immutable settings is reported as a conflict. Omission leaves lifecycle unmanaged; `state: Absent` deletes only a configuration whose live hash still matches the Operator's ownership record. The operator indexes references from Tenant specs, so creating or updating a referenced object enqueues every referencing Tenant without requiring or mutating labels or requiring write access to that object. Provisioned resources are retained when removed from the Tenant spec.

### RBAC Configuration

| Parameter | Description | Default |
|-----------|-------------|---------|
| `rbac.create` | Create RBAC resources | `true` |
| `discovery.resourceNamespaces` | Namespaces where the operator watches and reads referenced Secret and ConfigMap metadata. Empty keeps cluster-wide access. | `[]` |
| `serviceAccount.create` | Create service account | `true` |
| `serviceAccount.name` | Service account name | `""` (auto-generated) |
| `serviceAccount.annotations` | Service account annotations | `{}` |

By default the generated ClusterRole grants only `get`, `list`, and `watch` for Secrets and ConfigMaps. Set `discovery.resourceNamespaces` to restrict Secret and ConfigMap discovery to specific namespaces. The chart then omits the cluster-wide Secret and ConfigMap rule and creates a namespaced Role and RoleBinding in each listed namespace. The operator watches Secret and ConfigMap metadata in those namespaces only and reports `ResourceNamespaceNotAllowed` on a Tenant whose namespace is outside the list when the Tenant references a Secret or ConfigMap. Tenant discovery and all other resources remain cluster-wide. The Console ClusterRole does not grant Secret or ConfigMap access. The STS TLS Role in the operator namespace keeps `get` access to `sts-tls` in both TLS ownership modes, so the operator namespace does not need to be listed unless its Tenants are managed. The chart sets `OPERATOR_DISCOVERY_RESOURCE_NAMESPACES` to the comma-separated list. For non-Helm deployments, set the same environment variable directly. If `rbac.create=false`, create equivalent Roles and RoleBindings for the operator ServiceAccount in the listed namespaces. When `cosiDriver.enabled=true`, the separately deployed COSI driver keeps its own cluster-wide Secret and ConfigMap Role for BucketAccess credentials and ownership records.

```yaml
discovery:
  resourceNamespaces:
    - rustfs-system
    - rustfs-tenants
```

STS TLS access is isolated to a Role in the operator namespace: `get` on `sts-tls` when TLS is enabled, plus namespaced Secret `create` and `update` on `sts-tls` when `sts.tls.auto=true`.

### Other Configuration

| Parameter | Description | Default |
|-----------|-------------|---------|
| `openshift.enabled` | Omit chart-managed Deployment security contexts, set `hostUsers: false`, and delegate runtime identity to OpenShift SCC | `false` |
| `network.ipFamilyPolicy` | Optional Service `ipFamilyPolicy` for chart-managed Services | `""` |
| `network.ipFamilies` | Optional Service `ipFamilies` for chart-managed Services | `[]` |
| `namespace` | Namespace to deploy to | `""` (uses release namespace) |
| `commonLabels` | Labels to add to all resources | `{}` |
| `commonAnnotations` | Annotations to add to all resources | `{}` |

## Examples

### Custom Image and Tag

```bash
helm install rustfs-operator deploy/rustfs-operator/ \
  --set operator.image.repository=myregistry/operator \
  --set operator.image.tag=0.0.6
```

### Increased Resources

```bash
helm install rustfs-operator deploy/rustfs-operator/ \
  --set operator.resources.requests.cpu=200m \
  --set operator.resources.requests.memory=256Mi \
  --set operator.resources.limits.cpu=1000m \
  --set operator.resources.limits.memory=1Gi
```

### Leader Election for Helm Deployments

With the chart default behavior, `leaderElect` is automatically enabled when
`operator.replicas > 1` and disabled when `operator.replicas <= 1`:

```bash
helm install rustfs-operator deploy/rustfs-operator/ \
  --set operator.replicas=3
```

Override explicitly if needed (for example, to force single-leader mode in all cases):

```bash
helm install rustfs-operator deploy/rustfs-operator/ \
  --set operator.replicas=3 \
  --set operator.leaderElect=false
```

### Using a Values File

Create a custom `values.yaml`:

```yaml
operator:
  replicas: 2
  image:
    repository: myregistry/rustfs-operator
    tag: v0.2.0
  resources:
    requests:
      cpu: 200m
      memory: 256Mi
    limits:
      cpu: 1000m
      memory: 1Gi
  env:
    - name: RUST_LOG
      value: debug
  leaderElect:
```

Install with your custom values:

```bash
helm install rustfs-operator deploy/rustfs-operator/ -f custom-values.yaml
```

### STS PolicyBinding and Workload Token

Create a `PolicyBinding` in the target Tenant namespace. The binding authorizes one workload ServiceAccount to request temporary credentials for policies already defined in RustFS:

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

The workload should mount a projected ServiceAccount token with an audience matching `sts.audience`:

```yaml
apiVersion: v1
kind: ServiceAccount
metadata:
  name: reports-api
  namespace: reports
---
apiVersion: apps/v1
kind: Deployment
metadata:
  name: reports-api
  namespace: reports
spec:
  replicas: 1
  selector:
    matchLabels:
      app: reports-api
  template:
    metadata:
      labels:
        app: reports-api
    spec:
      serviceAccountName: reports-api
      containers:
        - name: app
          image: example/reports-api:latest
          volumeMounts:
            - name: rustfs-sts-token
              mountPath: /var/run/secrets/rustfs-sts
              readOnly: true
      volumes:
        - name: rustfs-sts-token
          projected:
            sources:
              - serviceAccountToken:
                  path: token
                  audience: sts.rustfs.com
                  expirationSeconds: 3600
```

The workload then calls the operator STS service with the target Tenant namespace and Tenant name:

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

Operator STS derives the issued session policy from the matched `PolicyBinding` policies. Every referenced policy must exist and resolve to a valid RustFS policy document. Caller-supplied `Policy` request parameters are rejected until the operator can prove they only narrow the `PolicyBinding` permissions.

## Creating Tenant Resources

After installing the operator, you can create Tenant resources. See the project root `examples/` directory for sample manifests:

```bash
kubectl apply -f examples/simple-tenant.yaml
```

## Upgrading

From a checkout of the target release, apply the CRDs before upgrading the Operator.
Helm leaves installed CRDs in place. The dedicated field manager takes ownership
of the chart-managed CRD fields, including CRDs originally created by Helm.

```bash
kubectl apply --server-side --force-conflicts \
  --field-manager=rustfs-operator-crd-upgrade \
  -f deploy/rustfs-operator/crds/tenant-crd.yaml
kubectl apply --server-side --force-conflicts \
  --field-manager=rustfs-operator-crd-upgrade \
  -f deploy/rustfs-operator/crds/policybinding-crd.yaml
```

When upgrading from 0.0.8, set `spec.disablePodDisruptionBudget: true` on any
Tenant whose Pool budgets you manage yourself. If the Operator will manage
the budgets, remove any existing budgets that select the same Pool Pods.
Complete this step before starting the new Operator.

Then upgrade the chart using your installation's values:

```bash
helm upgrade rustfs-operator deploy/rustfs-operator/ \
  --namespace rustfs-system
```

The default readiness timeout increases from one to five seconds in 0.0.9.
See the [release notes](../../CHANGELOG.md#upgrading-from-008) for StatefulSet
rollout behavior.

When adopting OpenShift mode on an existing installation, apply the CRDs first,
then upgrade the chart with `openshift.enabled=true`, and wait for the Operator
and Console rollouts before changing Tenant manifests. The chart upgrade rolls
only those Deployments; it does not rewrite Tenant or PVC API objects. The two
empty objects form one explicit delegation signal; a lone empty object retains
the Operator defaults for compatibility with legacy field-based clients.

Inventory existing paired empty objects with the `jq` preflight in the Operator
user guide before upgrading. This release changes such a pair from inheriting
Operator defaults to SCC delegation, so every match is a breaking migration
decision. Changing an existing Pool to `securityContext: {}` and
`containerSecurityContext: {}` changes its StatefulSet Pod template and causes
a Tenant Pod rollout. A changed SCC-assigned FSGroup can also trigger volume
ownership work during first mount; large volumes can start slowly, and CSI or
root-squash permission incompatibilities can prevent mount or write. Verify the
namespace SCC, arbitrary-UID image, and StorageClass with existing data, keep a
recoverable backup, and schedule a maintenance window. A single-replica Tenant
can be unavailable during restart, while a multi-replica Tenant temporarily
runs with reduced capacity.

Do not roll back to an Operator version that interprets explicit empty objects
as a request for the fixed RustFS UID/GID defaults. Such a controller can put
the fixed identity back into the StatefulSet template and OpenShift may reject
the resulting Pods. Recover by rolling forward or restore a complete security
context that is valid for the namespace SCC before downgrading.

Likewise, disabling `openshift.enabled` or rolling the chart back to a version
without this profile reintroduces the chart's fixed Operator/Console identities
and rolls those Deployments. Confirm that the namespace SCC permits those
identities before doing so; otherwise keep the profile enabled and roll forward.

This release adds secure defaults to generated RustFS Pods and containers.
Existing compatible Tenants whose StatefulSet templates do not already contain
those values will roll on their next reconciliation. Schedule the upgrade in a
maintenance window: a single-replica Tenant can be unavailable during restart,
and a multi-replica Tenant temporarily runs with reduced capacity. Verify every
Tenant image first. Known incompatible images are blocked before rollout, and
mutable tags, digest references, or custom repositories are blocked under an
effective `RuntimeDefault` profile unless the Tenant carries an image-bound
acknowledgement. Before upgrade, either pin a verified RustFS 1.0.0 or later
release tag, or verify the effective image and set
`operator.rustfs.com/runtime-default-image-ack` to that exact image reference:

```yaml
metadata:
  annotations:
    operator.rustfs.com/runtime-default-image-ack: "registry.example.com/rustfs/rustfs@sha256:<digest>"
spec:
  image: "registry.example.com/rustfs/rustfs@sha256:<digest>"
```

The Operator also removes legacy Tenant workload Roles and RoleBindings and
disables automatic Kubernetes API token mounting for generated Tenant
ServiceAccounts. Existing default-ServiceAccount Tenants roll once to apply the
Pod template change. A custom image that calls the Kubernetes API must use a
user-owned ServiceAccount with the required token projection and a
least-privilege Role/RoleBinding under names other than the legacy
`{tenant}-role` and `{tenant}-role-binding`, then set `spec.serviceAccountName`.
Do not downgrade after reconciliation: an older Operator recreates the legacy
broad workload RBAC.

The annotation must change when the image reference changes and cannot override
a known-incompatible official alpha or beta.1 through beta.8 reference that is
not digest-qualified. For `tag@digest`, Kubernetes pulls by digest; after
verifying that exact digest, acknowledge the complete reference. Mutable tags can
change content without changing the annotation, so prefer an immutable digest
in production.

The built-in RustFS image fallback is now `rustfs/rustfs:1.0.0`, replacing
`rustfs/rustfs:1.0.0-beta.10`. Tenants without `spec.image` and without a
`TENANT_RUSTFS_IMAGE` Operator environment override roll to that pinned release
on reconciliation. Set `spec.image` explicitly to control future server upgrades.

Treat this as a one-way workload security migration. Once this Operator has
reconciled a Tenant, do not downgrade directly to a version that predates the
restricted defaults: restricted admission rejects the older workload template,
while clusters without that admission can roll back to weaker settings. Recover
by rolling forward to this version or a newer fixed version.

Existing manifests that omit `users[].credsSecret` remain compatible. Wait for
the new Operator rollout to complete before relying on an explicit user Secret
reference; older binaries continue using the same-name Secret convention.

## Console UI

The published `rustfs/operator` image contains both the Console backend (Rust API,
`/api/v1/*`) and the exported `console-web` static frontend. By default the chart
deploys one Console service that serves both `/` and `/api/v1` from the same pod,
so browser requests are same-origin and do not need CORS.

### Same-origin deployment (recommended)

Serve the Console service under **one HTTPS host**:

1. Enable the Console and Ingress in `values.yaml`:

   ```yaml
   console:
     enabled: true
     ingress:
       enabled: true
       className: nginx
       hosts:
         - host: console.example.com
   ```

2. Install/upgrade the chart. The Ingress routes `/` and `/api/v1` to the Console
   service. The embedded frontend is built with `NEXT_PUBLIC_API_BASE_URL=/api/v1`
   by default. If you intentionally test over plain HTTP, set
   `CONSOLE_COOKIE_SECURE=false` in `console.env`; do not use that setting for
   production.

No CORS configuration is needed on the backend for this setup. The reverse
proxy must preserve the public Host/authority; if it rewrites the Host, add the
public Console origin to `CORS_ALLOWED_ORIGINS` so logout origin checks succeed.

Console sessions are stored in process. Users paste a Kubernetes ServiceAccount
bearer token only during login; after validation, the Console encrypts that
token in memory and stores only a random session ID in the browser cookie.
Logout removes the session immediately. The chart requires
`console.replicas=1` and uses a Recreate rollout; restarts and upgrades
invalidate existing sessions and require users to sign in again. Custom
deployments must preserve the same replica and rollout constraints.

When upgrading from an older release configured with multiple Console replicas,
set `console.replicas=1` first and expect brief downtime plus forced sign-in.
Before rolling back to a release without server-side sessions, scale the Console
Deployment to zero, perform the rollback, then restore one replica so the two
cookie formats never overlap.

### Console JWT secret

The Console encrypts in-process session data with a `jwt-secret`. By default the
chart generates a random secret on first install and stores it in
`<release>-console-secret` in the operator namespace, reusing it across upgrades.
To manage the secret value outside the chart, either set `console.jwtSecret` or
reference an existing Secret:

```yaml
console:
  existingSecret: my-console-jwt
```

The referenced Secret must live in the operator namespace and contain a
`jwt-secret` key (generate one with `openssl rand -base64 32`). When
`console.existingSecret` is set, the chart does not create its own Console Secret
and the Console Deployment reads `JWT_SECRET` from the existing Secret.
`console.existingSecret` and `console.jwtSecret` are mutually exclusive.

> Note: externally managed Secrets do not automatically trigger a Console
> restart when the value of that Secret changes. Rotate the Secret value and
> restart the Console Deployment manually (e.g. `kubectl rollout restart`)
> for the new `jwt-secret` to take effect.

### Backend CORS (when frontend is on a different host)

If the frontend is served from another host (e.g. `https://ui.example.com`) and the API at `https://api.example.com`, set allowed origins on the console backend:

```yaml
console:
  env:
    - name: CORS_ALLOWED_ORIGINS
      value: "https://ui.example.com"
    # Required when the frontend and API are cross-site, so browsers send the
    # session cookie on credentialed CORS requests.
    - name: CONSOLE_COOKIE_SAME_SITE
      value: "None"
```

Multiple origins (e.g. dev + prod): comma-separated, e.g. `"https://ui.example.com,http://localhost:3000"`.

### Legacy Split Frontend

`console.frontend.enabled=true` still deploys a separate `console-web` image for
installations that intentionally keep frontend and backend images separate. In
that mode the Ingress routes `/api` to the Console backend and `/` to the split
frontend service.

### Console login token

The Console login form expects a Kubernetes ServiceAccount bearer token. For
the chart-managed Console ServiceAccount, generate a short-lived token with:

```bash
kubectl -n rustfs-system create token rustfs-operator-console --duration=24h
```

Paste the printed token into the Console login form. Use the namespace and
ServiceAccount name from your Helm release if they differ from the defaults;
the Helm install notes print the exact command for the deployed release.

## Verifying the Installation

Check that the operator is running:

```bash
kubectl get pods -n rustfs-system -l app.kubernetes.io/name=rustfs-operator
```

View operator logs:

```bash
kubectl logs -n rustfs-system -l app.kubernetes.io/name=rustfs-operator -f
```
