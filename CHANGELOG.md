<!--
Copyright 2026 RustFS Team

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

# Changelog

All notable changes to RustFS Operator are documented in this file. The format is based on
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and releases follow
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- The Operator Helm chart accepts `discovery.resourceNamespaces` to restrict Secret and ConfigMap metadata discovery to selected namespaces. The chart replaces the cluster-wide Secret/ConfigMap read rule with namespaced Roles and RoleBindings, the operator controller watches and reads Secrets and ConfigMaps only in the listed namespaces (skipping tenant monitoring and STS credentials outside the scope), and Tenants outside the list report `ResourceNamespaceNotAllowed` when they reference a Secret or ConfigMap. The separately deployed COSI driver keeps its own cluster-wide Secret and ConfigMap Role when enabled. The chart also removes unused Secret and ConfigMap access from the Console ClusterRole and grants the operator namespaced `get` access to the `sts-tls` Secret whenever STS TLS is enabled.
- Tenant `spec.podAnnotations` adds custom annotations to the Pod template of every storage pool.
- The Operator Helm chart accepts `dashboard.annotations` on every bundled Grafana dashboard ConfigMap, including the annotation used by a Grafana sidecar to select a folder.
- The Operator Helm chart can install the storage recording rules required by the main Grafana dashboard as a `PrometheusRule`. Set `dashboard.prometheusRule.enabled=true` to enable it; it is disabled by default and requires the Prometheus Operator CRDs. The rules are vendored from RustFS revision `7d8ba20`, the same revision as the dashboards.
- The COSI driver accepts an optional `publicEndpoint` parameter on `BucketAccessClass` for the S3 URL in BucketAccess credentials. The driver continues to use `endpoint` for bucket operations.
- Added `TENANT_MTLS_READINESS_PROBE=rustfs` (and `RUSTFS_MTLS_READINESS_PROBE=rustfs`) to run the built-in `rustfs health --ready --insecure --timeout 2` mTLS readiness probe on RustFS images carrying `rustfs health` (including distroless images without `curl`), while keeping `curl` (also accepted as `exec`) as the default and `tcp` / `tcpSocket` for older distroless images.

### Changed

- Schedule downtime to upgrade RustFS, the Operator and COSI together. Apply the updated Tenant CRD before restarting the Operator. Tenant Pods set `RUSTFS_ADMIN_LEGACY_ON_S3=false` and require Admin V5 on port `9001`, separate from S3 on `9000`. Map each COSI S3 endpoint to its management URL in `cosiDriver.managementEndpoints`. Management requests never fall back to older Admin APIs.
- Finish pending IAM changes, COSI grants and revocations, and pool decommissions before shutdown. The new Tenant status and COSI records track request IDs, resource revisions and pool runs. Older operations without matching records require manual review. Migrate unverified managed users to new access keys.
- The Operator Console uses the RustFS theme and navigation, with namespace and state filters, mobile tenant cards, and tenant-specific deletion confirmations. The tenant menu includes instructions for opening a cluster-internal Console from a local browser.

### Fixed

- The bundled Grafana dashboard update filters RustFS metrics in the main dashboard, including bucket usage, by the selected storage cluster. A Grafana instance that monitors several RustFS clusters no longer mixes their RustFS metrics in one panel. The [chart README](deploy/rustfs-operator/README.md#grafana-dashboard-configuration) describes the required cluster ID label and recording rules. The dashboards are vendored from RustFS revision `7d8ba20`.
- The Console preserves user and group IDs entered in scientific notation and treats whitespace-only input as an unset ID when creating or editing a tenant.
- The standalone nginx Console frontend preserves the forwarded port when redirecting to the login page.

## [0.0.9]

### Added

- Tenant `spec.tiers` registers S3, RustFS, and MinIO remote tiers and rotates credentials when their Secret changes. Bucket lifecycle rules can move current and noncurrent object versions to a tier once it is ready.
- Buckets support declarative default encryption for new objects with SSE-S3 or SSE-KMS. The Operator validates the key configuration and reports conflicts when an externally modified setting would be overwritten.
- Tenant `spec.tls.caTrust.clientCaSecretRef` enables mutual TLS for client and peer connections with cert-manager. Operator admin and STS requests use a client certificate.
- Tenant `spec.readinessProbe` configures the initial delay, timeout, period, and success and failure thresholds for each Pool.
- The Operator manages a PodDisruptionBudget for each eligible Pool, using drive placement and online drive counts to preserve the write quorum for the `STANDARD` storage class during node drains.
- The [Helm installation guide](deploy/rustfs-operator/README.md#installing-the-chart) includes versioned installation commands and an Argo CD Application for the public chart repository.

### Fixed

- Tenant provisioning checks existing buckets with `HeadBucket` before attempting creation. Busy buckets can reach `Ready` even when repeated creation requests would time out. COSI retains its ownership check for same-name buckets.
- The PodDisruptionBudget calculation treats path-only drive endpoints on a single-node deployment as belonging to one server.
- Helm defaults to `docker.io/rustfs/operator` for the Operator, Console, and COSI driver. CI checks source and packaged image versions against the release tag. Both Helm charts are packaged from the Docker release commit, or from the requested tag for manual publication.

### Upgrading from 0.0.8

1. Apply the CRDs from the 0.0.9 Operator chart before upgrading the controller. Helm leaves installed CRDs in place. See the [upgrade commands](deploy/rustfs-operator/README.md#upgrading).
2. If you manage PodDisruptionBudgets yourself, set `spec.disablePodDisruptionBudget: true` on those Tenants before the new Operator starts. If the Operator will manage the budgets, remove existing budgets that select the same Pool Pods. Kubernetes rejects evictions when two budgets select one Pod.
3. Plan for a StatefulSet rollout. The default readiness timeout increases from one to five seconds. Tenants using the default ServiceAccount roll eligible Pods with `RollingUpdate` and partition zero. A custom ServiceAccount preserves the existing strategy and partition. Set `spec.readinessProbe.timeoutSeconds: 1` to retain the previous timeout.

## [0.0.8] - 2026-10-03

### Changed

- Docker builds in CI and image publication use the smaller `dind-sm-standard-2` runners.

## [0.0.7] - 2026-09-09

### Added

- Optional `rustfs-tenant` Helm chart for a Tenant and separate API/Console Ingress
  or HTTPRoute resources, with backend TLS policies, native YAML/Kustomize examples,
  and networking lifecycle documentation. Existing CRDs and controller behavior are unchanged.

- Tenant `spec.oidc.extraCaCertSecretRef` for validated, reloadable custom CA trust used by
  RustFS OIDC outbound connections.
- Tenant `spec.additionalVolumes` and `spec.additionalVolumeMounts` for Kubernetes-native file
  injection into every RustFS Pool workload.
- Tenant `spec.network` for Service IP families and IPv6 listen addresses, plus dual-stack binds
  for operator observability, STS, and Console sockets.
- Tenant `spec.hostUsers` and OpenShift `hostUsers: false` defaults for `restricted-v3`.
- Tenant bucket canned anonymous access and ConfigMap-sourced bucket policies.
- Declarative Tenant bucket lifecycle rules with drift-aware ownership and explicit removal.
- Declarative Tenant bucket versioning and Object Lock default retention with drift-aware ownership.
- Helm chart `cosiDriver.enabled` to deploy the RustFS COSI (`rustfs.objectstorage.k8s.io`)
  driver alongside the upstream provisioner sidecar, with dedicated ServiceAccount/RBAC.
- Seven built-in RustFS Grafana dashboards, published by default as sidecar-discoverable
  ConfigMaps with configurable labels and namespace.

### Fixed

- Reject multi-pool Tenants containing a single-node single-disk pool before applying pool workloads, matching RustFS startup constraints.
- Reject additional volume mounts that overlap operator-managed data, logging, TLS, or OIDC paths.

- Explicit private bucket access now removes operator-managed policies, and primary Service IP
  family changes recreate managed Services instead of repeatedly failing immutable-field updates.
- Provisioning now requeues transient RustFS admin/S3 and Kubernetes failures instead of leaving
  policies, users, and buckets failed until an unrelated object change.

### Changed

- Updated the default RustFS server image from `rustfs/rustfs:1.0.0-beta.10` to
  `rustfs/rustfs:1.0.0`.
- Documented that distinct-physical-disk erasure failures and a separate data-plane operator are
  outside this controller's scope.
- Refreshed the Console dashboard and tenant navigation with semantic status colors, clearer primary
  actions, and responsive sidebar behavior.

## [0.0.6] - 2026-08-22

### Added

- Restricted Pod Security defaults for generated RustFS workloads.
- Configurable Kubernetes cluster DNS domains and generated TLS SAN coverage.
- Kubernetes STS support with PolicyBinding authorization and managed or external TLS.
- OpenShift installation support that delegates UID and FSGroup selection to SCC admission.
- Tenant credential, RPC authentication, KMS, certificate, and provisioning lifecycle validation.

### Changed

- Removed legacy Tenant workload Roles and RoleBindings and disabled automatic ServiceAccount token
  mounting for generated RustFS workloads.
- Changed `sts.tls.auto` from `true` to `false`; installations must now provide the STS TLS Secret
  unless Operator-managed certificate generation is explicitly enabled.
- Restricted Console to one replica with a `Recreate` deployment strategy because sessions are
  process-local. Console restarts and session Secret rotation invalidate active sessions.
- Tightened validation for credentials, security contexts, public TLS SANs, pool volume counts, and
  immutable PVC template fields.
- Required an explicit runtime-image acknowledgement when a Tenant overrides the default RustFS
  image.
- Defaulted chart-managed Operator and Console images to the immutable chart `appVersion` instead
  of the mutable `latest` tag.

### Fixed

- Made repeated blocked status updates idempotent and hardened leader-election loss handling.
- Tolerated transient node lookup failures while preserving Pod cleanup safety.
- Protected existing RustFS users during provisioning reconciliation.
- Corrected monitoring responses wrapped by the RustFS API.
- Corrected STS SigV4 query encoding, bounded session duration, and rotated managed TLS certificates.
- Revoked Console sessions on logout and prevented pool volume-count overflow.
- Added finalizer RBAC required by Kubernetes and OpenShift admission.

### Security

- Applied authentication to an explicit protected Console API router instead of relying on a
  fail-open path allowlist.
- Added admission limits for unauthenticated Console login and STS requests.
- Required cryptographically strong Console session keys and rejected empty credential Secrets.
- Bounded generated TLS SAN work and HTTP metrics label cardinality.

### Upgrade notes

#### Apply CRDs before upgrading the controller

Helm does not upgrade CRDs already installed from a chart's `crds/` directory. Apply both packaged
CRDs before the Helm upgrade:

```bash
kubectl apply --server-side --force-conflicts \
  --field-manager=rustfs-operator-crd-upgrade \
  -f deploy/rustfs-operator/crds/tenant-crd.yaml
kubectl apply --server-side --force-conflicts \
  --field-manager=rustfs-operator-crd-upgrade \
  -f deploy/rustfs-operator/crds/policybinding-crd.yaml
```

#### Review Tenant Kubernetes API access

The Operator removes legacy Tenant workload RBAC and renders
`automountServiceAccountToken: false`. Standard RustFS workloads do not need Kubernetes API access.
Custom sidecars or scripts that do need it must use a user-owned ServiceAccount, least-privilege
RBAC, and an explicit projected token. This migration changes the StatefulSet Pod template and
causes a rolling restart.

#### Choose the STS TLS owner

The new default is `sts.tls.auto=false`. Pre-create the configured STS TLS Secret with `tls.crt`,
`tls.key`, and `ca.crt`, or explicitly preserve the previous behavior with:

```yaml
sts:
  tls:
    auto: true
```

#### Plan Console session interruption

The Console now uses one replica and a `Recreate` rollout. Plan for a brief Console interruption;
users must authenticate again after a restart or session Secret rotation. Tenant data-plane traffic
is unaffected.

#### Rollback considerations

- Back up Tenant resources, Helm values, and the installed CRDs before upgrading.
- Do not downgrade CRDs automatically; keep the newer schema unless compatibility with the older
  controller has been verified.
- An older Operator may recreate legacy Tenant RBAC and revert the ServiceAccount token setting,
  causing another Tenant rollout and restoring broader Kubernetes API access.
- Pin Operator and RustFS images independently, then verify Tenant readiness and S3 read/write data
  before and after any rollback.

[Unreleased]: https://github.com/rustfs/operator/compare/0.0.9...HEAD
[0.0.9]: https://github.com/rustfs/operator/compare/0.0.8...0.0.9
[0.0.8]: https://github.com/rustfs/operator/compare/0.0.7...0.0.8
[0.0.7]: https://github.com/rustfs/operator/compare/0.0.6...0.0.7
[0.0.6]: https://github.com/rustfs/operator/compare/0.0.5...0.0.6
