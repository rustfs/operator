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

# RustFS Operator 使用手册

本文档面向需要在 Kubernetes 上部署、配置和运维 RustFS Operator 的用户，作为 Operator 技术使用手册。

English version: [operator-user-guide.md](operator-user-guide.md)

## 1. 概述

RustFS Operator 用于在 Kubernetes 中管理 RustFS 对象存储集群。用户通过命名空间级别的 `Tenant` 自定义资源描述期望的 RustFS 集群，Operator 负责创建和维护运行 RustFS 所需的 Kubernetes 资源。

Operator 提供以下能力：

- `Tenant` CRD（`rustfs.com/v1alpha1`）：声明 RustFS pool、持久化、调度、凭据、TLS、日志、加密和初始化 provisioning。
- 控制器 reconciliation：维护 Tenant ServiceAccount、Service、StatefulSet、PVC 模板、状态条件和 Kubernetes Event。
- Helm Chart：位于 `deploy/rustfs-operator/`，用于安装 Operator。
- Operator Console API 和 UI：用于 Operator 管理场景。
- 可选 Operator STS：基于 Kubernetes 工作负载身份签发临时 RustFS 凭据。
- 可选 Tenant provisioning：自动创建 RustFS canned policy、普通用户和 bucket。
- Metrics、健康检查，以及可选 Prometheus Operator 集成。

注意区分以下服务：

| 组件 | 用途 | 默认端口 |
|------|------|----------|
| Tenant 内 RustFS S3 API | S3 兼容对象存储访问 | `9000` |
| RustFS Tenant Console | 单个 RustFS Tenant 的 Web Console | `9001` |
| Operator Console API/UI | Operator 管理 API 和 UI | `9090` |
| Operator STS | 临时凭据签发接口 | `4223` |
| Operator observability endpoint | `/metrics`、`/healthz`、`/readyz` | `8080` |

## 2. 架构模型

一个 `Tenant` 就是一个 RustFS 集群。一个 Tenant 可以包含一个或多个 pool，但同一个 Tenant 内的所有 pool 会组成一个统一的 RustFS 集群，不是冷热分层或性能分层。

如果你需要独立性能、独立生命周期、独立权限边界或独立管理边界，请创建多个 Tenant，而不是在一个 Tenant 内用多个 pool 模拟多个集群。

创建 Tenant 后，Operator 会创建并维护：

- 未配置 `serviceAccountName` 时创建一个 ServiceAccount；Operator 不会向 Tenant
  workload 授予 Kubernetes API 权限；
- headless Service：`{tenant}-hl`，用于 StatefulSet peer DNS；
- S3 Service：`{tenant}-io`，端口 `9000`；
- Tenant Console Service：`{tenant}-console`，端口 `9001`；
- 每个 pool 一个 StatefulSet；
- PVC 模板：`vol-0`、`vol-1` 等；
- 自动生成的 RustFS 环境变量，例如 `RUSTFS_VOLUMES`、`RUSTFS_ADDRESS`、`RUSTFS_CONSOLE_ADDRESS` 和 `RUSTFS_CONSOLE_ENABLE`。

## 3. 前置条件

- Kubernetes v1.30 或更高版本。
- 使用 Helm 安装时需要 Helm 3.0 或更高版本。
- 可满足 Tenant PVC 的 StorageClass。
- 已配置目标集群访问权限的 `kubectl`。
- 能够拉取配置的 Operator 镜像和 RustFS 镜像。
- 可选：启用 `ServiceMonitor` 或 `PrometheusRule` 时需要 Prometheus Operator。
- 可选：使用 cert-manager 管理 Tenant TLS 时需要 cert-manager。

## 4. 安装 Operator

Operator STS 默认启用 TLS，但默认不自动生成证书。安装前，需要在 Operator namespace
中预创建包含 `tls.crt`、`tls.key` 和 `ca.crt` 的 `sts-tls` Secret。Kind 等开发环境可通过
`--set sts.tls.auto=true` 显式启用自动生成。

使用仓库内 Helm Chart 安装：

```bash
helm install rustfs-operator deploy/rustfs-operator/ \
  --namespace rustfs-system \
  --create-namespace
```

在 OpenShift 上，应让 SCC 管理 Operator、Console 和可选独立前端的运行身份：

```bash
helm upgrade --install rustfs-operator deploy/rustfs-operator/ \
  --namespace rustfs-system \
  --create-namespace \
  --set openshift.enabled=true
```

该行为与 MinIO Operator 的安装方式一致：Chart 管理的 Deployment 不渲染 Pod
和容器 `securityContext`，由安装 namespace 的 SecurityContextConstraints（SCC）
分配合法 UID 和 FSGroup。这仅表示 manifest 与 SCC 兼容，不代表已获得 OpenShift
认证。普通 Kubernetes 安装必须保留默认的 `openshift.enabled=false`。当
`openshift.enabled=true` 时，Chart 会为 Operator/Console Deployment 设置
`hostUsers: false`；Tenant 在 `spec.hostUsers` 或 OpenShift 空 securityContext
对下同样会渲染该字段，以满足 `restricted-v3` 对用户命名空间的要求。

仅有 SCC 兼容 manifest 还不够，RustFS server 镜像也必须支持 SCC 分配的任意 UID。
部署 Tenant 前，应确认 `/data`、`/logs` 等镜像层可写目录属于 group `0`，并且 group
权限与 owner 权限相同。如果这些目录仍为 `10001:10001`、权限 `0750`，即使 Pod spec
不再固定 UID 也无法兼容；Operator 不能修复镜像内部的文件所有权。

可选独立前端应保持关闭，除非其镜像已验证 nginx 运行目录支持任意 UID，并能绑定
非特权端口。仅让 SCC 分配身份不能修复不兼容的前端镜像。

验证 Operator 和 Console Pod：

```bash
kubectl get pods -n rustfs-system
kubectl logs -n rustfs-system \
  -l app.kubernetes.io/name=rustfs-operator,app.kubernetes.io/component=operator \
  -f
```

升级已有安装：

```bash
# Helm 不会升级 Chart crds/ 目录中已经存在的 CRD。
kubectl apply --server-side --force-conflicts \
  --field-manager=rustfs-operator-crd-upgrade \
  -f deploy/rustfs-operator/crds/tenant-crd.yaml
kubectl apply --server-side --force-conflicts \
  --field-manager=rustfs-operator-crd-upgrade \
  -f deploy/rustfs-operator/crds/policybinding-crd.yaml
helm upgrade rustfs-operator deploy/rustfs-operator/ \
  --namespace rustfs-system
```

请先更新 CRD，再升级 Operator，确保 API Server 能接受新版本 Controller
引入的字段。CRD 是集群级资源，并由所有 Tenant namespace 共享，升级前应审查变更。
专用 field manager 会显式接管 Chart 管理的 CRD 字段，因此也适用于最初由 Helm
创建的 CRD。

已有安装启用 OpenShift 支持时，应严格按以下顺序执行：先应用两个 CRD，再使用
`openshift.enabled=true` 升级 Chart，等待 Operator 和 Console rollout 完成，最后
更新 Tenant 安全上下文。升级 Controller 前，应先盘点 Tenant 和 Pool 两个层级已有的
成对空对象：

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

此版本会有意把成对的 `{}`/`{}` 从“继承 Operator 默认值”改为“委托给平台
准入控制器”；单独出现的空对象仍保持旧行为。每一条扫描结果都必须作为破坏性迁移
决定处理：需要保留 Operator 默认值时，应在升级前删除这两个字段；只有验证目标 SCC
和镜像后，才能保留这一对空对象。

Chart 升级不会改写 Tenant 或 PVC API 对象。把已有 Pool 改成成对空安全上下文会改变
StatefulSet Pod template 并滚动该 Pool。SCC 分配的 FSGroup 发生变化时，kubelet 或
CSI driver 在首次挂载时还可能修改卷内权限；大容量卷启动会变慢，`fsGroupPolicy`、
root-squash 或权限行为不兼容的存储甚至可能挂载或写入失败。应先用已有数据验证
StorageClass，保留可恢复备份，并安排维护窗口。单副本 Tenant 在重启期间可能不可用，
多副本 Tenant 会暂时以较低容量运行。不要降级到会把空对象对重新解释为固定 UID/GID
的旧 Controller，否则 OpenShift SCC 可能拒绝回滚后的 Pod。应向前升级；或者先恢复
一套符合 SCC 的完整安全上下文，再执行降级。
关闭 `openshift.enabled` 或回滚到没有该配置的 Chart 也会重新引入 Operator/Console
固定身份并滚动这些 Deployment；只有 namespace SCC 允许这些固定 ID 时才能执行。

未配置 `users[].credsSecret` 的已有 manifest 保持兼容。只有在新 Operator rollout
全部完成后，才能依赖显式的 user Secret 引用；旧 binary 仍会按 user 同名规则读取
Secret。

此版本会为生成的 RustFS Pod 和容器补充安全默认值。已有兼容 Tenant 的
StatefulSet template 如果尚未包含这些值，会在下一次 reconcile 时发生滚动更新。
请在维护窗口内升级：单副本 Tenant 在重启期间可能不可用，多副本 Tenant 会暂时以
较低容量运行。应先核对每个 Tenant 的镜像。已知不兼容镜像会在 rollout 前被阻断；
只要最终生效的 profile 为 `RuntimeDefault`，可变 tag、digest 引用或自定义仓库都需要
与镜像绑定的确认注解。
升级前应固定到已验证的 RustFS 1.0.0 或更高 release tag；也可先验证实际生效的镜像，
再将 `operator.rustfs.com/runtime-default-image-ack` 设置为完全相同的镜像引用。

Operator 还会删除旧版本为 Tenant workload 创建的 Role 和 RoleBinding，并禁止其
自动挂载 Kubernetes API token。使用默认 ServiceAccount 的已有 Tenant 会因 Pod
template 变化发生一次滚动更新。若自定义镜像需要调用 Kubernetes API，必须在升级前
创建用户自管的 ServiceAccount 并配置所需 token projection，以非旧版
`{tenant}-role`、`{tenant}-role-binding` 的名称绑定最小权限 Role，再设置
`spec.serviceAccountName`。只给默认生成的 ServiceAccount 增加 RBAC 不足以恢复访问，
因为其 Pod template 会禁用 token 挂载。`createServiceAccountRbac` 仅作为已忽略的
兼容字段保留。

内置 RustFS 镜像 fallback 现已从 `rustfs/rustfs:1.0.0-beta.10` 更新为
`rustfs/rustfs:1.0.0`。未设置 `spec.image`，且 Operator 没有配置
`TENANT_RUSTFS_IMAGE` 环境变量覆盖的 Tenant，会在 reconcile 时滚动到该固定版本。
若希望 RustFS 升级节奏独立于 Operator 默认值，应显式设置 `spec.image`。

应将此次变更视为单向 workload security migration。新版本 Operator 完成 Tenant
reconcile 后，不要直接降级到尚未提供这些 restricted 默认值的旧版本。旧 Controller
会省略新增的 seccomp 和容器安全字段，并重新创建旧版宽权限 workload RBAC：
restricted 准入可能拒绝 Pod 更新；未启用 restricted 准入的集群则可能把 workload
滚动回较弱配置。故障恢复应向前升级到当前版本或更新的修复版本。

卸载：

```bash
helm uninstall rustfs-operator --namespace rustfs-system
```

## 5. Helm 配置

建议通过 values 文件管理安装配置：

```bash
helm upgrade --install rustfs-operator deploy/rustfs-operator/ \
  --namespace rustfs-system \
  --create-namespace \
  -f values.yaml
```

常用配置分组：

| 配置段 | 用途 |
|--------|------|
| `openshift` | Operator、Console 和可选前端 Deployment 的 SCC 兼容渲染；默认关闭。 |
| `operator` | Operator Deployment 副本数、镜像、资源、探针、metrics、调度、leader election 和 Tenant monitor。 |
| `sts` | Operator STS 端点、Service 端口、TokenReview audience 和 TLS。 |
| `serviceAccount` / `rbac` | Operator ServiceAccount 和 RBAC 创建策略。 |
| `discovery` | 可选的 `resourceNamespaces` 列表，将 Secret 和 ConfigMap 的元数据监听与读取限制在指定命名空间；留空则保持集群范围发现。 |
| `console` | Operator Console 后端/UI Deployment、Service、session 加密密钥、Ingress、资源和可选独立前端。 |
| `clusterDomain` | Kubernetes 集群 DNS 域，用于 Tenant peer URL、自动生成的 TLS SAN 和 operator STS 自动 TLS。默认 `cluster.local`。 |
| `namespace` | Chart 资源命名空间覆盖；默认使用 Helm release namespace。 |
| `commonLabels` / `commonAnnotations` | 添加到 Chart 管理资源上的统一 label 和 annotation。 |

未认证的 STS 与 Console 登录路由使用彼此独立的进程级准入控制。对应 Helm 配置为
`sts.admission` 与 `console.loginAdmission`，分别控制每秒请求数、突发容量、最大并发、
请求体大小和端到端超时。默认值为每秒 5 个请求、突发 10、最大并发 16、64 KiB 和
30 秒。限制按进程生效，因此 STS 总容量随 `operator.replicas` 增长，登录总容量随
`console.replicas` 增长。同一进程内，一个端点的所有客户端和 Tenant 路径共享同一个
令牌桶与并发池；它是全局负载卸载上限，并不保证客户端之间的公平性。繁忙或恶意来源
可以耗尽本进程配额，导致路由到该进程的其他客户端或 Tenant 请求被拒绝。如需按来源
保证公平性，应在可信 Ingress 或其他能够可靠识别身份的边界实施。

生产风格 values 示例：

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

配置说明：

- `operator.leaderElect` 可以不配置；当 `operator.replicas > 1` 时 Chart 会自动启用 leader election。
- 保持 `console.replicas=1`。Console 会话保存在进程内，Chart 使用 Recreate 升级策略，避免新旧 cookie 格式混跑；升级时现有会话会失效。自定义 Deployment 也必须保持这两个约束。
- 从多 Console 副本的旧版本升级前，先把 `console.replicas` 调整为 `1`；升级会有短暂 Console 不可用，用户需要重新登录。回滚到不支持服务端会话的旧版本前，先把 Console Deployment 缩容到零，完成回滚后再恢复一个副本，避免两种 cookie 格式同时在线。
- 生产环境应使用 HTTPS 并保持 `CONSOLE_COOKIE_SECURE` 启用。仅本地 HTTP 调试时才关闭。
- `sts.tls.auto=false` 是默认值。必须预创建包含外部签发的 `tls.crt`、`tls.key` 和 `ca.crt` 的 `sts-tls`，否则 Operator 会输出可执行的错误信息并启动失败。替换该 Secret 可手动轮换证书；有效的新证书会在五分钟内热加载，刷新失败时继续使用最后一个有效配置。
- Kind 等开发环境需要显式设置 `sts.tls.auto=true`，由 Operator 管理自签 CA。服务端证书有效期为一年，并在到期前 30 天轮换，同时复用同一个十年期 CA。Operator 托管的 `sts-tls` Secret 保存 `ca.key`，使叶证书续期不会破坏现有客户端信任；复制或备份该 Secret 时，运维必须确保这个敏感私钥不会离开预期的安全边界。只有旧策略迁移或 CA 自身进入 30 天续期窗口时才会更换 CA。旧策略生成的 Operator 托管 Secret 不包含 `ca.key`，升级后会被替换一次，因此需要同步刷新客户端信任的 `ca.crt`。十年期 CA 临近到期时，应结合 CA 到期指标安排一次协调后的信任更新。当 `rbac.create=true` 时，Chart 在 Operator 命名空间创建 Role：只要启用 STS TLS，就允许 `get` 名为 `sts-tls` 的 Secret；仅当 `sts.tls.auto=true` 时才额外允许在 Operator 命名空间内 `create` Secret，并将 `update` 限定到 `sts-tls`。其他 Secret 和 ConfigMap 访问保持只读或限制在 `discovery.resourceNamespaces` 内。当 `rbac.create=false` 时，必须为 Operator ServiceAccount 自行提供等效的 Role 和 RoleBinding：将 `get` 限定到 `sts-tls`，并在 `sts.tls.auto=true` 时允许在 Operator 命名空间内 `create` Secret、将 `update` 限定到 `sts-tls`。
- 请监控 `rustfs_operator_sts_tls_certificate_expiry_timestamp_seconds` 和 `rustfs_operator_sts_tls_ca_expiry_timestamp_seconds`。

## 6. 创建 Tenant

本地开发请选用支持 Admin V5 且内嵌 Console 能读取 S3 和 STS 地址配置的 RustFS 镜像。部署前请替换示例镜像标签。以下三项 `spec.env` 适用于本节的两条本地端口转发命令。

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

应用并检查：

```bash
kubectl apply -f tenant.yaml
kubectl get tenant dev-minimal
kubectl get pods,pvc,svc -l rustfs.tenant=dev-minimal
```

等待 Pod Ready：

```bash
kubectl wait --for=condition=ready pod \
  -l rustfs.tenant=dev-minimal \
  --timeout=300s
```

访问 Tenant S3 API：

```bash
kubectl port-forward svc/dev-minimal-io 9000:9000
```

保持上述端口转发运行，在另一个终端转发 Console 端口，然后用浏览器打开 `http://127.0.0.1:9001`。

```bash
kubectl port-forward svc/dev-minimal-console 9001:9001
```

推荐从 `examples/` 目录选择示例开始：

| 示例 | 使用场景 |
|------|----------|
| `examples/minimal-dev-tenant.yaml` | 最小可用开发 Tenant。 |
| `examples/secret-credentials-tenant.yaml` | 基于 Secret 的管理员凭据。 |
| `examples/provisioning-tenant.yaml` | 初始化 policy、user 和 bucket。 |
| `examples/production-ha-tenant.yaml` | 高可用生产风格配置。 |
| `examples/multi-pool-tenant.yaml` | 一个统一 Tenant 集群内的多 pool 配置。 |
| `examples/custom-rbac-tenant.yaml` | 自定义 ServiceAccount 和 RBAC。 |

## 7. Tenant 配置说明

### 7.1 Tenant 命名

Tenant 名称必须兼容 DNS-1035，且长度不超过 55 个字符，因为 Operator 会派生 `{tenant}-console` 等 Service 名称。

建议使用小写名称，以字母开头，仅包含小写字母、数字和 `-`。

### 7.2 Pool 配置

`spec.pools` 是必填字段。每个 pool 会创建一个 StatefulSet。

关键字段：

| 字段 | 用途 |
|------|------|
| `name` | Pool 名称，用于 label、StatefulSet 名称和 peer DNS。同一个 Tenant 内必须唯一。 |
| `servers` | 该 pool 的 RustFS Pod 数量。必须大于 `0`。创建后不可变。 |
| `persistence.volumesPerServer` | 每个 server 挂载的 PVC 数量。必须大于 `0`。创建后不可变。 |
| `persistence.volumeClaimTemplate` | 每个数据卷的 PVC spec，可在创建时设置容量、access mode 和 StorageClass；创建后这些字段不可变。 |
| `persistence.path` | 数据卷挂载基础路径。默认 `/data`，最终路径为 `{path}/rustfs0`、`{path}/rustfs1` 等。 |
| `nodeSelector`、`affinity`、`tolerations`、`topologySpreadConstraints` | Pool 级调度控制。 |
| `resources` | Pool 容器资源 request 和 limit。 |
| `priorityClassName` | Pool 级 PriorityClass 覆盖。 |

Operator admission 检查：

- `servers` 和 `persistence.volumesPerServer` 必须大于 `0`。
- Pool 名称必须唯一。
- Pool peer DNS label 必须满足 Kubernetes DNS label 长度限制。
- 已存在 pool 的 `servers` 和 `volumesPerServer` 不能原地修改。

Operator 不校验 RustFS 存储布局、erasure set 大小或 storage class parity 是否被支持。这些检查由 Tenant workload 启动后的 RustFS 自行完成。

示例：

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

### 7.3 凭据配置

生产环境建议使用 `spec.credsSecret`。Secret 必须与 Tenant 在同一 namespace，并包含 `accesskey` 和 `secretkey` 两个 key；两个值都必须是不含 NUL 字节的有效 UTF-8，且 trim 后至少为 8 个 UTF-8 字节。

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

凭据优先级：

1. `spec.credsSecret`。
2. `spec.env` 中显式配置 `RUSTFS_ACCESS_KEY` 和 `RUSTFS_SECRET_KEY`。
3. RustFS 内置默认值。默认值仅适合开发测试。

#### 独立的节点间 RPC Secret

生产环境建议配置 `spec.rpcSecret`，避免节点间 RPC 认证依赖管理员凭据。
Secret 必须与 Tenant 位于同一 namespace，不需要 Tenant 路由标签：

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

所选值必须是有效 UTF-8、不能为空、不能包含 NUL 字节，并且不能是
`rustfsadmin`。Secret 更新会触发 spec 中引用它的所有 Tenant，包括多个 Tenant
共享同一个 Secret 的情况。配置的 Secret 校验通过后，Operator 会报告
`RpcAuthReady=True`。更新 Secret 不会改变已运行 Pod 的进程环境；协调重启和
热加载不在此功能范围内。

#### OIDC 自定义 CA 信任

当 RustFS 使用私有 CA 签发证书的 OIDC provider 时，配置
`spec.oidc.extraCaCertSecretRef`。Secret 必须与 Tenant 位于同一 namespace，所选 key
必须包含一个或多个 PEM 编码的 CA 证书：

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
      # key 默认是 ca.crt
  # pools: ...
```

Operator 会在应用 workload 前校验每张证书，把所选 key 挂载到
`/var/run/rustfs/oidc-extra-ca/ca.pem`，并将 `RUSTFS_EXTRA_CA_CERT` 设置为该路径。
该 volume 刻意不使用 `subPath`，因此 Kubernetes 可以把 Secret 更新投射到运行中的
Pod。Secret 更新会触发所有引用该 Secret 的 Tenant 重新 reconcile，但不会触发 Pod
滚动更新。该功能支持 RustFS GA 以及之后的镜像。有效的托管配置会报告
`OidcTrustReady=True`。该条件表示最近一次 reconcile 检查的 Secret key 包含有效 CA
bundle，无法证明所有 Pod 已经读取相同 Secret 版本，也无法证明 OIDC provider 可以访问。

Kubernetes 会分别向每个 Pod 投射 Secret 更新。轮换 CA 时，应先发布同时包含当前根证书
和新根证书的 bundle，等待每个 RustFS Pod 读取该 bundle，并检查 OIDC discovery、JWKS
读取和登录流程。完成 provider 证书切换并确认所有 Pod 信任新根证书后，才可删除旧根
证书。无效的 Secret 原位更新可能先进入 Pod，随后 Operator 才会报告
`OidcTrustReady=False`。

此配置只扩展 RustFS 出站 OIDC 连接的信任，不等同于配置进程级 TLS 和服务端 mTLS
信任的 `spec.tls.caTrust`。省略该字段时，`spec.env` 中显式提供的
`RUSTFS_EXTRA_CA_CERT` 仍会按非托管环境变量传入。

#### 附加 Volume 和 VolumeMount

对于没有 Tenant 专用字段的文件，可以使用 `spec.additionalVolumes` 和
`spec.additionalVolumeMounts`。这两个字段采用 Kubernetes `Volume` 和 `VolumeMount`
结构，并应用到每个 Pool 的 RustFS 容器：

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

每个附加 VolumeMount 必须引用 `additionalVolumes` 中的 Volume。Operator 会拒绝重复
名称、相对路径、`..` 路径组件、等价路径，以及与数据、日志、TLS、OIDC 管理路径形成
相同、父目录或子目录关系的配置。Kubernetes 负责校验 VolumeSource，并把 Secret 和
ConfigMap 更新投射到 Pod。需要让更新进入运行中的 Pod 时，请勿使用 `subPath`。修改这
两个字段会改变 StatefulSet PodTemplate，并触发滚动更新。应用包含这些字段的 Tenant
之前，需要更新 CRD。

### 7.4 工作负载配置

常用 Tenant 级字段：

| 字段 | 用途 |
|------|------|
| `image` | RustFS server 镜像。未配置时依次使用 `TENANT_RUSTFS_IMAGE` 和固定 fallback `rustfs/rustfs:1.0.0`。 |
| `imagePullSecret` | 镜像拉取 Secret。 |
| `imagePullPolicy` | RustFS 镜像拉取策略。 |
| `scheduler` | 自定义 scheduler 名称。 |
| `env` | 额外 RustFS 容器环境变量。不要覆盖 Operator 自动管理的变量。 |
| `oidc` | OIDC 专用设置，包括用于出站 OIDC 信任的同 namespace 自定义 CA Secret。 |
| `additionalVolumes` | 添加到每个 RustFS Pod 的 Kubernetes Volume。 |
| `additionalVolumeMounts` | 添加到每个 Pool 中 RustFS 容器的 VolumeMount。 |
| `serviceAccountName` | RustFS Pod 使用的自定义 ServiceAccount。 |
| `createServiceAccountRbac` | 已废弃的兼容字段，不再生效；自定义 ServiceAccount 所需 RBAC 必须显式管理。 |
| `priorityClassName` | Tenant 级 PriorityClass。 |
| `lifecycle` | Kubernetes 容器 lifecycle hook。 |
| `podManagementPolicy` | StatefulSet pod management policy。 |
| `podAnnotations` | 写入每个存储池 Pod 模板的注解，值为字符串。Operator 保留 `operator.rustfs.com/tls-hash` 用于证书更新。 |
| `podDeletionPolicyWhenNodeIsDown` | 节点 NotReady/Unknown 时的 Pod 删除策略。 |
| `disablePodDisruptionBudget` | 设为 `true` 时不再为各 Pool 创建 PodDisruptionBudget，并删除 Operator 已创建的 PodDisruptionBudget。 |
| `securityContext` | 所有 RustFS Pool 的 Pod SecurityContext 覆盖。 |
| `containerSecurityContext` | 所有 Pool 的 RustFS 容器 SecurityContext 覆盖。 |
| `hostUsers` | 可选的 Pod `hostUsers`。`false` 会隔离用户命名空间（`restricted-v3`）。OpenShift 空 securityContext 对也会默认渲染为 `false`。 |
| `network` | 可选的 Service `ipFamilyPolicy`/`ipFamilies` 以及 RustFS 监听地址。省略时保持 IPv4 `0.0.0.0`。IPv6 或双栈集群应设置 `ipFamilies: [IPv6]` 或 `ipFamilyPolicy: PreferDualStack`，使 Service 和 `RUSTFS_ADDRESS` 使用 `[::]`。`ipFamilies` 有顺序，第一个元素是主地址族；修改主地址族或移除显式列表会重建 Tenant Service，并可能造成短暂的端点中断。 |

这两个字段也可配置在每个 `spec.pools[]` 条目上。Pool 级字段会按字段覆盖
Tenant 级字段，Tenant 级字段再覆盖 Operator 默认值。Operator 默认设置
`runAsNonRoot: true`、`RuntimeDefault` seccomp、禁止权限提升并丢弃全部 Linux
capabilities，满足 Kubernetes Pod Security `restricted` 对应要求。显式覆盖可以
放宽这些默认值，因此可能被集群准入策略拒绝。为兼容存量配置，显式配置
`runAsUser: 0` 和 `runAsNonRoot: false` 时仍允许运行，但 Operator 会输出警告；
UID 0 场景未设置 `runAsNonRoot` 时也会推导为 `false`。建议迁移到非零 UID；
root 工作负载不能用于 `restricted` namespace。

如果已手动给 StatefulSet 的 Pod 模板添加注解，请将同名注解和当前字符串值写入 Tenant 的 `spec.podAnnotations`。值相同的存储池可以直接交给 Operator 管理，无需重建 Pod。之后在 Tenant 中修改或删除该注解即可，模板上的其他自定义注解会保留。如果在同一次修改中更新镜像并删除仍由双方管理的注解，该存储池的 Pod 模板可能更新两次。

在 OpenShift 上，应在 Pool 级使用显式空对象，把运行身份和容器安全设置交给
namespace SCC；该契约与 MinIO Operator 保持一致：

```yaml
spec:
  hostUsers: false
  pools:
    - name: pool-0
      securityContext: {}
      containerSecurityContext: {}
```

完整示例见 `examples/openshift-tenant.yaml`。省略字段与显式空对象对的含义不同：省略
表示使用 RustFS 默认值，成对的 `{}`/`{}` 表示由 SCC 管理；单独空对象为兼容旧配置
仍保留默认值。普通 Kubernetes 集群若没有其他准入控制器补充等价设置，不应使用这
一空对象对。把已有 Pool 更新成该形式会滚动 StatefulSet Pod。示例有意使用占位镜像，
必须替换为经过验证、支持任意 UID 的 RustFS 镜像。

`RuntimeDefault` 还要求 RustFS 镜像能够在容器运行时默认 seccomp 下启动。
`rustfs/rustfs:1.0.0-beta.8` 的 Tokio runtime 启用了 io_uring，因此不兼容；
请使用包含 [rustfs/rustfs#4364](https://github.com/rustfs/rustfs/pull/4364)
或更高版本的构建。当有效 seccomp profile 为 `RuntimeDefault` 时，Operator 会在
创建或滚动 StatefulSet 前保守阻止官方 RustFS `1.0.0-alpha.*` 以及 beta.1 至
beta.8 镜像（包括对应的 `-glibc` 变体）。兼容的 `Localhost` profile 仍可作为高级
显式覆盖。该门禁覆盖官方 Docker Hub、GHCR 和 Quay 仓库。官方 `latest` 等可变 tag、
无 tag 镜像、自定义仓库以及所有 digest 引用（包括 `tag@digest`）都无法进行版本验证。
在 `RuntimeDefault` 下，Operator 会阻止这些引用，除非 Tenant 注解
`operator.rustfs.com/runtime-default-image-ack` 与实际生效的镜像引用完全一致。该专用
确认与镜像引用绑定，引用变化时必须同步更新；已有 seccomp 配置不会被当作镜像确认。
例如：

```yaml
metadata:
  annotations:
    operator.rustfs.com/runtime-default-image-ack: "registry.example.com/rustfs/rustfs@sha256:<digest>"
spec:
  image: "registry.example.com/rustfs/rustfs@sha256:<digest>"
```

验证镜像后，可通过原始 YAML 编辑器或 `kubectl` 设置该注解。可变 tag 也可以使用匹配
注解，但 tag 后续可能在注解不变的情况下指向不同内容，这表示用户明确接受该剩余风险；
生产环境应优先使用不可变 digest。该注解不能覆盖没有 digest 的已知不兼容官方
alpha 或 beta.1 至 beta.8 引用。对于 `tag@digest`，Kubernetes 实际按 digest
拉取镜像，因此 digest 具有决定性；验证该精确 digest 后，可以确认完整镜像引用。

请先在 RustFS 可能调度到的每个节点上安装 profile，再配置相对于容器运行时的路径，
例如：

```yaml
spec:
  securityContext:
    seccompProfile:
      type: Localhost
      localhostProfile: profiles/rustfs-io-uring.json
```

seccomp 与 AppArmor profile 的合法类型为 `RuntimeDefault`、`Localhost` 和
`Unconfined`。`Localhost` 必须设置非空 `localhostProfile`，其他类型不得设置该字段。
seccomp Localhost profile 必须是相对向下路径，且不能包含 `..` 路径段；AppArmor
Localhost profile 不能包含首尾空白，长度不能超过 4095 字节。Operator 会在创建或
滚动 StatefulSet 前拒绝无效值。

`readOnlyRootFilesystem` 可配置但默认不启用；启用时需要根据镜像配置为 `/logs`、
`/tmp` 等运行路径提供可写卷。

Console 的专用安全配置表单仅管理存量 Pod 级 UID/GID 字段。请通过 Console 原始
YAML 编辑器或 `kubectl` 配置 `seccompProfile`、`containerSecurityContext` 和
Pool 级覆盖。

Operator 会自动管理以下环境变量：

- `RUSTFS_VOLUMES`
- `RUSTFS_ADDRESS`
- `RUSTFS_CONSOLE_ADDRESS`
- `RUSTFS_CONSOLE_ENABLE`
- `RUSTFS_ADMIN_LEGACY_ON_S3` 固定为 `false`，在 `{tenant}-console:9001` 启用 Admin V5，`{tenant}-io:9000` 不开放管理路由。Operator 会忽略 `spec.env` 中的冲突设置。
- `RUSTFS_KMS_*` 变量；请改用 `spec.encryption` 配置
- 配置 `spec.oidc.extraCaCertSecretRef` 时的 `RUSTFS_EXTRA_CA_CERT`
- 启用 TLS 时的 RustFS TLS 相关变量

如果浏览器跨源访问数据服务，在 `spec.env` 中将 `RUSTFS_CONSOLE_S3_ENDPOINT` 和 `RUSTFS_CONSOLE_STS_ENDPOINT` 分别设为浏览器能访问的 S3 和 RustFS STS 地址。即使共用同一数据地址，也要同时填写两项。将 Tenant Console 的确切来源加入 `RUSTFS_CORS_ALLOWED_ORIGINS`，包括协议和非默认端口。Operator 不会根据 Service DNS 或监听地址推断外部网址。生产部署请使用 HTTPS，限制管理服务的访问范围，并让证书覆盖客户端使用的域名。启用 Tenant TLS 时，Operator 还会访问 `{tenant}-console.{namespace}.svc.{clusterDomain}`，证书也应覆盖该域名。

如果同源代理已将 STS、S3 签名请求和预签名下载转发到数据端口，可以省略上述三项浏览器配置。请将内嵌 Console 和 Admin V5 转发到管理端口，并保留签名使用的主机名和路径。

对于单 pool 的单节点单盘 Tenant，`RUSTFS_VOLUMES` 会渲染为本地数据路径，例如 `/data/rustfs0`。多 pool Tenant 和其他布局仍会通过 Tenant headless Service 渲染 peer DNS URL，并由 RustFS 在运行时校验。当 Kubernetes 集群 DNS 域不是 `cluster.local` 时，请设置 Helm chart 的 `clusterDomain`；自动生成的 TLS SAN 也会使用同一个域。

多 pool Tenant 不能包含单节点单盘 pool。Operator 会在应用 pool 工作负载前拒绝这种拓扑，包括从独立单节点单盘 Tenant 新增 pool 的扩容操作。多 pool Tenant 中每个 pool 至少需要两个存储端点（`servers × volumesPerServer >= 2`）；不同大小的 pool 和单节点多盘 pool 仍然允许，但仍需满足 RustFS 的纠删码集合及 parity 校验。

`podDeletionPolicyWhenNodeIsDown` 支持以下值：

- `DoNothing`：不自动删除 Pod。
- `Delete`：发起 best-effort 普通 Pod 删除；当 kubelet 不可达时，它不会强制释放 StatefulSet identity。
- `ForceDelete`：使用 `gracePeriodSeconds=0` 强制删除 Pod。
- `DeleteStatefulSetPod`：Longhorn 兼容模式，强制删除 down node 上卡住的 StatefulSet Pod。
- `DeleteDeploymentPod`：Longhorn 兼容模式，强制删除 down node 上卡住的 Deployment Pod。
- `DeleteBothStatefulSetAndDeploymentPod`：Longhorn 兼容模式，同时处理 StatefulSet 和 Deployment Pod。

强制删除可能影响数据一致性。只有当存储后端和运维流程明确支持该故障处理方式时才应启用。强制删除要求 Node 对象已删除，或 Node 带有对目标 Pod 生效且未被该 Pod tolerate 的 `node.kubernetes.io/out-of-service` taint，确保 volume detach fencing 是显式的。启用 force 类策略前，必须先确认节点已经关机或被隔离；删除 Node 对象会被视为这一运维断言。

#### Pod disruption budget

Operator 为每个 Pool 创建一个 PodDisruptionBudget，名称与该 Pool 的 StatefulSet 相同，选择该 Pool 的 Pod。`minAvailable` 等于 Pool 的服务器数减去在所有纠删集对 `STANDARD` 存储类保持写仲裁的前提下可以同时不可用的服务器数，依据 RustFS admin API 报告的磁盘分布计算：

- 一个有 `d` 块盘、标准校验盘数为 `p` 的纠删集，在线盘数不少于 `d - p` 时保持写仲裁；数据盘与校验盘数量相等时需要 `d - p + 1`；
- 一台服务器持有该纠删集的 `k` 块盘时，它下线会带走 `k` 块盘，因此该纠删集可容忍 `floor(冗余盘数 / k)` 台服务器不可用；
- 取 Pool 内所有纠删集中的最小值；
- `p` 为 RustFS 报告的标准校验盘数。各 Pool 的校验盘数不同时 RustFS 不报告该值，此时与 RustFS 一样，每个纠删集按其大小使用自动校验盘数。

离线磁盘会占用可中断余量，因为 Pod 在部分磁盘离线时仍保持 Ready。离线磁盘耗尽余量时，`minAvailable` 等于服务器数，在磁盘恢复之前该 Pool 的任何 Pod 都不能被驱逐。存在离线磁盘时，Operator 每 60 秒重新读取磁盘分布。RustFS 无法报告磁盘分布时，现有 PodDisruptionBudget 同样设为服务器数。

PodDisruptionBudget 只保护以当前校验盘数写入的 `STANDARD` 存储类对象。以 `REDUCED_REDUNDANCY`（默认 EC:1）写入的对象，或在配置变更前以更低标准校验盘数写入的对象，在 drain 使 Pool 处于 `minAvailable` 时可能无法读取。

无法在保持写仲裁的情况下失去一台服务器的 Pool（例如单服务器或双服务器 Pool）不会创建 PodDisruptionBudget。只有当所有 Pool 都完成滚动更新、全部就绪且没有进行退役时，才会创建或更新 PodDisruptionBudget。节点 drain 在驱逐下一个 Pod 会低于 `minAvailable` 时停止。

Operator 只修改和删除属于该 Tenant 的 PodDisruptionBudget。如果已存在同名且不属于该 Tenant 的 PodDisruptionBudget，Operator 不会修改它，并记录 `PodDisruptionBudgetConflict` 警告事件。设置 `spec.disablePodDisruptionBudget: true` 会删除 Operator 创建的 PodDisruptionBudget。

从不支持 PodDisruptionBudget 的 Operator 版本升级：

1. 升级 chart，使 CRD 包含 `disablePodDisruptionBudget`，ClusterRole 包含 `policy/poddisruptionbudgets` 权限。
2. 如需继续自行管理 PodDisruptionBudget，请在新 Operator 镜像启动前为这些 Tenant 设置 `spec.disablePodDisruptionBudget: true`。
3. 否则请删除自行创建的、选择 Pool Pod 的 PodDisruptionBudget。Kubernetes 会拒绝驱逐被多个 PodDisruptionBudget 选中的 Pod，两者同时存在时 drain 无法驱逐该 Pool 的任何 Pod。

### 7.5 TLS

Tenant TLS 通过 `spec.tls` 配置。

关键字段：

| 字段 | 用途 |
|------|------|
| `mode` | 当前可用配置为 `disabled` 或 `certManager`。`external` 是保留模式，目前会阻塞 reconcile。 |
| `mountPath` | TLS 挂载路径。默认 `/var/run/rustfs/tls`。 |
| `rotationStrategy` | 当前支持 `Rollout`。`HotReload` 会被 CRD 接受，但目前会阻塞 reconcile。 |
| `enableInternodeHttps` | RustFS 节点间通信是否使用 HTTPS。 |
| `requireSanMatch` | 是否要求证书 SAN 匹配生成的 DNS 名称。默认 `true`。 |
| `certManager` | 兼容旧版本的单证书配置。`certificates` 为空且 `mode: certManager` 时必须设置 `secretName`。 |
| `certificates` | 多个服务端证书配置，会被渲染到 RustFS TLS 目录供 SNI 使用。必须且只能有一个条目设置 `default: true`，非默认条目必须设置 `hosts`。 |
| `caTrust` | RustFS 进程级信任配置。它控制 `ca.crt`、`client_ca.crt`、`RUSTFS_TRUST_SYSTEM_CA` 和服务端 mTLS，不会按 SNI host 分别生效。 |

cert-manager 证书示例：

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

当 `manageCertificate: true` 时，`issuerRef` 也是必填项。Operator 会创建或更新 cert-manager `Certificate`，等待引用的 Secret 就绪，校验 `tls.crt` 和 `tls.key`，并在未配置其它 CA trust source 时使用 `ca.crt`。
兼容旧版本的单证书写法中，省略 `includeGeneratedDnsNames` 时按 `true` 处理。

公有域名和内部域名使用不同证书时：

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

默认条目会被投影到 `mountPath` 根目录下的 `rustfs_cert.pem` 和 `rustfs_key.pem`，供 RustFS 作为 fallback 证书和节点间 HTTPS 证书使用。每个 `hosts` 值会被投影为 RustFS SNI 子目录，例如 `s3.example.com/rustfs_cert.pem` 和 `s3.example.com/rustfs_key.pem`。
配置了 `certificates` 时，省略 `includeGeneratedDnsNames` 只有在 `default: true` 证书条目中才按 `true` 处理。非默认条目只包含 `hosts` 和 `certManager.dnsNames`，除非显式设置 `includeGeneratedDnsNames: true`。
当 `enableInternodeHttps: true` 时，默认托管证书必须覆盖 operator 和 `RUSTFS_VOLUMES` 实际使用的 RustFS peer DNS 名称。应保持 `includeGeneratedDnsNames` 启用，或在 `hosts` / `certManager.dnsNames` 中显式列出必需名称。使用自定义 Kubernetes DNS 域的集群应设置 Helm chart 的 `clusterDomain`；必需名称会使用 `.svc.<clusterDomain>`。外部证书必须覆盖 headless Service FQDN（`<tenant>-hl.<namespace>.svc.<clusterDomain>`）和 pod FQDN；类似 `*.<tenant>-hl.<namespace>.svc.<clusterDomain>` 的 wildcard 可以覆盖生成的 pod FQDN。
当配置了 `caTrust.clientCaSecretRef`（启用 mTLS）时：
- Operator 会为 RustFS 容器设置 `RUSTFS_SERVER_MTLS_ENABLE=true`，并将 `RUSTFS_VOLUMES` 中的所有节点间地址切换为 `https://`。由于 RustFS 在 `9000` 端口同时承载 S3 API 与节点间 RPC 流量，所有连往 `:9000` 的 TLS 连接（包括客户端到 Pod 和 Pod 间连接）都必须提供受 `client_ca.crt` 信任的客户端证书。
- 默认证书的 `tls.crt` 和 `tls.key` 会同时投影到 `mountPath` 下的 `rustfs_cert.pem`/`rustfs_key.pem` 以及 `client_cert.pem`/`client_key.pem`；`clientCaSecretRef` 会投影为 `client_ca.crt`，且 Operator 在调用管理接口与 STS 时也会使用该默认证书作为客户端身份。
- 当 `manageCertificate: true` 且未指定 `certManager.usages` 时，默认 `Certificate` 会自动请求 `usages: ["server auth", "client auth"]`，并在标记 TLS Ready 前校验签发的默认证书具备客户端认证用途且由 `clientCaSecretRef` 信任。
- 默认的就绪探针（`TENANT_MTLS_READINESS_PROBE=curl` 或 `exec`）通过回环地址检查 Pod 数据端的 `/health/ready`，使用挂载的服务端 CA 或镜像的系统根证书验证 `<tenant>-hl.<namespace>.svc.<clusterDomain>`。升级前确认签发机构、证书 SAN 和信任根支持该域名。存活和启动探针仍使用 `9000` 端口的 `tcpSocket`。
- 镜像中的 `rustfs health` 支持 `--server-name` 时，可设置 `TENANT_MTLS_READINESS_PROBE=rustfs-strict`。该探针无需 curl，通过 Pod 回环地址连接，并验证与默认探针相同的 Headless Service 域名。
- 对于内置 `rustfs health` 的镜像，包括没有 `curl` 的 distroless 镜像，设置 `TENANT_MTLS_READINESS_PROBE=rustfs` 会执行 `rustfs health --ready --insecure --timeout 2`。此模式提供客户端证书并跳过服务端证书校验。
- 对于没有上述两个命令的旧镜像，可设置 `TENANT_MTLS_READINESS_PROBE=tcp`（或 `tcpSocket`）检查 `9000` 端口是否接受连接。TCP 探针可能在 TLS 或读仲裁就绪前就将 Pod 标为 Ready。详见 [rustfs/rustfs#9256](https://github.com/rustfs/rustfs/issues/9256) 和 [rustfs/rustfs#10579](https://github.com/rustfs/rustfs/issues/10579)。
- 由于 `rustls` 要求客户端信任根包含 `basicConstraints: CA:TRUE`，请使用基于 CA 证书（`isCA: true`）的 `cert-manager` CA `Issuer`，而不是直接使用签发叶子证书的 `selfSigned` `Issuer`。

配置了 `certificates` 时，进程级 trust 应放在顶层 `caTrust` 或 `default: true` 证书条目的 `caTrust` 中。旧的 `certManager.caTrust` 只对单证书写法生效，非默认条目上的 `certManager.caTrust` 会被拒绝。

### 7.6 日志配置

Tenant 日志通过 `spec.logging` 配置。

模式：

| 模式 | 用途 |
|------|------|
| `stdout` | 默认且推荐。日志由 Kubernetes 从 stdout/stderr 采集。 |
| `emptyDir` | 临时本地日志，适合调试；Pod 重启后丢失。 |
| `persistent` | 使用 PVC 持久化日志。仅应使用独立于 RustFS 的外部存储。 |

不要把 RustFS 启动日志存储到 RustFS 自己里面。这会产生循环依赖：服务启动前对象存储接口尚不可用。

示例：

```yaml
spec:
  logging:
    mode: stdout
```

### 7.7 加密 / KMS

Tenant 加密通过 `spec.encryption` 配置。

支持的 backend：

| Backend | 用途 |
|---------|------|
| `local` | 文件型本地 KMS key 目录和本地 master key。目录必须是绝对路径，必须位于 RustFS 数据 PVC mount 下的子目录，且整个 Tenant 所有 pool 的 server 总数必须为 1。 |
| `vault` | HashiCorp Vault endpoint，需要包含 `vault-token` 的 Secret。 |

Local KMS 不使用 `kmsSecret`；即使设置也会被忽略。请通过 `spec.encryption.local.masterKeySecretRef` 配置本地 master key，它会映射到 RustFS 的 `RUSTFS_KMS_LOCAL_MASTER_KEY`。默认情况下，Local KMS 会把 key 文件存放在第一块数据 PVC mount 下，例如 `persistence.path` 为 `/data` 时使用 `/data/rustfs0/.kms-keys`。多 server Tenant 应使用 Vault KMS。`allowInsecureDevDefaults: true` 会映射到 `RUSTFS_KMS_ALLOW_INSECURE_DEV_DEFAULTS=true`，只能用于开发环境，因为 RustFS 可能用 plaintext-dev-only 方式保存 Local KMS key material。

升级提示：旧版本 Operator 的 Local KMS 默认目录是 `/data/kms-keys`，该路径不在数据 PVC 下。Operator 不会自动迁移 key 文件。对于仍使用旧隐式默认值，或显式设置了旧路径的已有 Local KMS Tenant，Operator 会阻断 reconcile 或 StatefulSet 滚动更新；请先把旧目录中的 key 文件和 `.master-key.salt` 复制到新的 PVC 持久化目录，继续使用同一个本地 master key Secret，然后显式设置 `spec.encryption.local.keyDirectory` 为该子目录。

Local 示例：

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

Vault 示例：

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

### 7.8 初始化 Provisioning

Operator 可以在 Tenant workload Ready 后自动创建 RustFS policy、user、远程 tier 和 bucket。需要配置：

- `spec.credsSecret`：RustFS 管理员凭据。
- `spec.policies`：从 ConfigMap 读取 policy document。
- `spec.users`：普通用户。每个 user 必须至少直接绑定一个 policy。
- `spec.tiers`：bucket 生命周期迁移操作使用的远程存储层（tier）。
- `spec.buckets`：bucket、版本控制、Object Lock 及默认保留策略、匿名访问（`Private` / `Download` / `Upload` / `Public`），或来自 ConfigMap 的自定义 bucket policy。非 `Private` 的 `anonymous` 值与 `policy` 互斥。未设置 `policy` 时，显式设置 `anonymous: Private` 会删除此前由 Operator 应用的 bucket policy；若现有 policy 不归 Operator 管理，则报告冲突而不删除。为兼容旧对象，`Private` 与 `policy` 同时存在时继续以自定义 policy 为准。两者都省略时，Operator 不会改写已有 bucket policy，并会保留所有权记录供后续显式切换为 `Private` 时校验。

Bucket 版本控制和 Object Lock 采用声明式但保守的调和策略。`versioning: true` 启用版本控制。`versioning: false` 会让从未启用版本控制的 bucket 保持原状，或在版本控制已启用后请求 S3 `Suspended`；省略该字段时保持现状，除非 Object Lock 要求先启用版本控制。`objectLock: true` 会在版本控制启用后开启 Object Lock。Object Lock 不可关闭；当线上 bucket 已启用 Object Lock 时，Operator 会拒绝 `objectLock: false` 或暂停版本控制。`objectLockConfiguration` 管理默认保留规则：省略 `state` 等同于 `Present`，此时必须设置 `mode: Governance` 或 `Compliance` 以及 `days`；`state: Absent` 必须省略 `mode` 和 `days`，仅移除默认规则。完全省略 `objectLockConfiguration` 时，不管理已有默认保留规则。Operator 可以接管与声明完全相同的线上规则，但只有线上配置哈希仍与 status 中最后一次应用的配置一致时，才会替换或移除不同规则。默认保留策略只作用于之后创建的对象版本，不会追溯锁定已有版本。

Bucket 默认加密通过 `encryption` 声明。`mode: SSE-S3` 写入 S3 `AES256`，并要求 RustFS 具备 SSE-S3 密钥：Tenant 设置 `spec.encryption.enabled`，或在 `spec.env` 中提供 `RUSTFS_SSE_S3_MASTER_KEY`（base64 编码的 32 字节密钥，直接设置或来自 Secret key），Operator 会在应用 bucket 默认加密前校验该密钥。`mode: SSE-KMS` 写入 `aws:kms`，要求设置 `spec.encryption.enabled`，并使用 `kmsKeyId`；省略时使用 Tenant 的 `spec.encryption.defaultKeyId`。任一 key 变更时，Operator 会重新应用其拥有的配置。默认加密只作用于设置之后写入的对象，不会重新加密已有对象。`state: Absent`（不能包含 `mode` 和 `kmsKeyId`）表示移除该配置。Operator 可以接管与声明一致的线上配置，但只有线上配置哈希与 `status.provisioning.buckets` 中最后记录的配置一致时，才会替换或移除不同的配置。省略 `encryption` 时不会调用加密 API，也不会改动现有配置。

每个 bucket 还可以通过 `lifecycle.state: Present` 声明一个或多个 S3 生命周期规则。当前 schema 支持按正整数天数过期对象、按正整数天数清理未完成的分片上传、通过 `transition` 在零天或更多天后迁移当前版本，以及通过 `noncurrentVersionTransition` 在零天或更多天后迁移非当前版本；每条规则必须有唯一 ID、`Enabled` 或 `Disabled` 状态，并显式指定 prefix filter（`prefix: ""` 表示全部对象）。`lifecycle.state: Absent` 表示请求删除，且不能包含规则。Operator 可以接管与声明完全相同的现有配置，但没有 `status.provisioning.buckets` 中匹配的所有权哈希时，不会覆盖或删除不同的现有配置。省略 `lifecycle` 时不会调用 Lifecycle API，也不会改动现有配置。

迁移类操作会把数据移动到远程层（tier）。`storageClass` 是 tier 名称：可以是 `spec.tiers` 中声明的 tier，也可以是通过其他方式（例如 `rc ilm tier add`）在 RustFS 中注册的 tier。tier 名称只能包含大写 ASCII 字母、数字、`_` 和 `-`，`STANDARD` 和 `REDUCED_REDUNDANCY` 为保留名称。在应用包含迁移操作的生命周期配置之前，Operator 会检查所有被引用的 tier 是否存在；如果有 tier 尚未注册，bucket 会保持 `Pending` 状态并在消息中列出该 tier，Operator 会持续重试，因此可以在添加规则之后再注册 tier。被引用且在 `spec.tiers` 中声明的 tier 还必须处于 `Ready` 状态：该 tier 处于等待状态时 bucket 保持 `Pending`；该 tier 失败（例如 `TierConflict`）时 bucket 也会失败，并在消息中列出该 tier。

`spec.tiers` 用于注册兼容 S3 的远程 tier（`type: S3`、`RustFS` 或 `MinIO`）。tier 会先于 bucket 调和，因此生命周期规则可以引用同一 Tenant 中声明的 tier。每个 tier 需要设置远程 `endpoint` 和 `bucket`，可选的 `prefix` 和 `region`，以及 `credsSecret`：位于 Tenant namespace、包含 `accesskey` 和 `secretkey`（均至少 8 个字符）的 Secret。RustFS 不会返回 tier 的 secret key，因此 Operator 会在 `status.provisioning.tiers` 中记录 Secret 的 `resourceVersion`，并在 Secret 变更、`credsSecret` 指向另一个 Secret，或 RustFS 列出的 access key 与 Secret 不一致时更新 tier 凭据。RustFS 不能修改已注册 tier 的类型、endpoint、bucket、prefix 或 region：同名但配置不同的现有 tier 会报告为 `TierConflict` 且不会被改动；配置一致的现有 tier 会被接管。如果远程 prefix 中已有对象，RustFS 会拒绝注册该 tier；仅当该 prefix 属于此 Tenant 时（例如恢复之后）才设置 `force: true`。从 spec 中移除的 tier 会保留在 RustFS 中。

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
  # credsSecret 和 pools 参见下方完整示例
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

Kubernetes 或 RustFS 管理/S3 API 的瞬时失败（超时、429、5xx、连接错误、TLS 未就绪）会把 provisioning 条目保持为 `Pending` 并重新入队，而不会把 Tenant 标为 `Failed`。永久性 4xx 配置错误仍会失败并等待 spec 或对象变更。

ConfigMap、user Secret 和 tier Secret 必须位于 Tenant namespace。Operator 会从 Tenant spec 建立反向引用索引，因此被引用资源的创建或更新会触发所有引用它的 Tenant reconcile；无需要求或修改资源标签，也不需要对这些资源拥有写权限。

Policy document 由 RustFS 解析。请使用 `arn:aws:s3:::bucket` 和 `arn:aws:s3:::bucket/*` 这类 S3 ARN resource 写法；如需匹配所有 bucket，请使用 `arn:aws:s3:::*`。RustFS policy parser 不接受裸 `Resource: "*"`。

每个 `spec.users[]` 条目都可以通过 `credsSecret.name` 指定 Tenant namespace 中的 user credentials Secret。省略 `credsSecret` 时，Operator 继续读取与 `user.name` 同名的 Secret，以兼容旧版 manifest。显式引用是唯一来源；配置错误或 Secret 不存在时，不会再回退到同名 Secret。同一 Tenant 内解析后的 Secret 名称必须唯一；API 会拒绝重复引用，而在集群仍安装旧版 CRD、尚未启用该校验时，reconcile 也会阻止这些重复配置生效。不同 Secret 中的 `accesskey` 也必须唯一；reconcile 会先校验全部 user credentials，再修改任何 RustFS user，并拒绝所有冲突条目。

Secret 必须包含 `accesskey` 和 `secretkey`，或者 MinIO 兼容 key：`CONSOLE_ACCESS_KEY` 和 `CONSOLE_SECRET_KEY`。如果两种 key 同时存在，值必须一致。`user.name` 仍是声明和 status 中的逻辑标识，Secret 内的 `accesskey` 才是实际 RustFS user。user access key 至少 8 个字符，且不能包含空白、`=` 或 `,`；user secret key 至少 8 个字符。Secret 的选择和事件路由都来自 Tenant spec，不需要在 Secret 上添加 Tenant label。

更新 user Secret 的 `secretkey`，或者把 `credsSecret.name` 切换到具有相同 `accesskey` 的另一个 Secret，都会轮换对应 RustFS user 的凭据。首次成功 provisioning 后，`accesskey` 不可变；如需变更，请新建 user 条目和 Secret，迁移客户端后再移除旧条目。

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

删除行为是保守的：从 Tenant spec 移除已 provisioning 的资源时，实际 RustFS 资源会保留。

本 Operator 把这些对象 provisioning 到 Tenant 的 RustFS 集群中；独立的 data-plane operator 不在当前范围内。

### 7.9 Pool 生命周期

`spec.poolLifecycle` 用于显式 pool 生命周期请求。当前 PVC retention policy 为 `Retain`。

Decommission 请求示例：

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

升级控制器前先应用新的 Tenant CRD。退役请求通过无头 Service 的 DNS 直连目标池序号为 0 的 Pod，使用管理端口 9001。请确保网络策略允许访问，启用 TLS 时证书需覆盖该 Pod 的 DNS 名称。

重试时保持 `requestId` 不变。控制器会先将 V5 请求 ID 和池版本写入 `status.pools[].decommission.binding`，再提交变更。请等到 `binding.runName` 出现后再取消。已提交的操作缺失绑定、池或账号身份变化、无法确认退役任务时，控制器会暂停自动恢复。请先核对 RustFS 和已记录的状态，再决定是否发起新请求。不要修改绑定来强制清理。

删除 StatefulSet 前，控制器会再次核对已完成的任务及其 ETag，并使用已记录的 StatefulSet UID 和最新的 Kubernetes 资源版本作为删除条件。PVC 会保留。请求被明确拒绝后，请先排查原因，再使用新的请求 ID。

Pool 生命周期操作需要谨慎执行。操作前应确认备份，并验证 RustFS 层面的 decommission 行为。

## 8. Operator Console

Helm Chart 默认启用 Operator Console：`console.enabled=true`。

推荐同源部署：

```yaml
console:
  enabled: true
  ingress:
    enabled: true
    className: nginx
    hosts:
      - host: console.example.com
```

统一 Operator 镜像会通过同一个 Console Service 提供 `/` 和 `/api/v1`。该模式不需要后端 CORS 配置。反向代理必须保留公网 Host/authority；如果代理会改写 Host，请把公网 Console origin 加入 `CORS_ALLOWED_ORIGINS`，确保登出请求的 origin 校验通过。

Console 登录需要 Kubernetes ServiceAccount bearer token。Chart 管理的 Console ServiceAccount 可以这样生成短期 token：

```bash
kubectl -n rustfs-system create token rustfs-operator-console --duration=24h
```

将 token 粘贴到 Console 登录页。Console 会把验证后的 token 加密保存在进程内，浏览器 cookie 仅保存随机 session ID。登出会立即删除该会话；Console 重启或升级会使全部现有会话失效。
如果 Helm release 使用了自定义 namespace 或 `console.serviceAccount.name`，请以 Helm 安装提示中输出的命令为准。

本地 port-forward 调试：

```bash
kubectl -n rustfs-system port-forward svc/rustfs-operator-console 19090:9090
```

浏览器打开 `http://127.0.0.1:19090`。

## 9. Operator STS

Operator STS 允许 Kubernetes workload 使用 projected ServiceAccount token 换取临时 RustFS 凭据，权限由 `PolicyBinding` 控制。

STS 路由：

```text
POST /sts/{tenantNamespace}/{tenantName}
```

在目标 Tenant namespace 创建 `PolicyBinding`：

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

workload ServiceAccount token 的 audience 必须匹配 `sts.audience`，默认是 `sts.rustfs.com`。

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

workload 内调用 STS：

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

当前 STS 约束：

- STS 只为启用 TLS 的 Tenant 签发凭据。
- Operator STS 使用显式 Tenant 路由，路径中同时包含 namespace 和 Tenant name。
- `PolicyBinding` 至少需要引用一个 policy。
- 匹配到的 `PolicyBinding` 引用的每个 policy 都必须能解析为有效 RustFS policy 文档。
- 调用方传入的 `Policy` 请求参数会被拒绝；签发凭据只使用匹配的 `PolicyBinding` policies。
- 如果 Tenant 要求 Operator STS 调用 Tenant 时使用 client certificate，目前会被 Operator STS 拒绝。
- 如果 Tenant 所在命名空间不在 `discovery.resourceNamespaces` 中，Operator STS 会在读取凭据或 TLS Secret 之前拒绝请求，返回 HTTP 403 `TenantNamespaceNotAllowed`。

## 10. 监控和状态

查看 Tenant 状态：

```bash
kubectl get tenant -A
kubectl describe tenant -n <namespace> <tenant>
```

`status.currentState` 常见值：

- `Ready`
- `Reconciling`
- `Blocked`
- `Degraded`
- `NotReady`
- `Unknown`

重要 condition：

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

查看 Chart 管理的 observability endpoint：

```bash
kubectl -n rustfs-system port-forward svc/rustfs-operator-metrics 18080:8080
curl http://127.0.0.1:18080/healthz
curl http://127.0.0.1:18080/readyz
curl http://127.0.0.1:18080/metrics
```

固定基数指标 `rustfs_operator_unauthenticated_requests_total{endpoint,outcome}` 覆盖所有
STS 与 Console 登录请求。可用以下查询汇总所有副本的端点 QPS；`outcome` 取值为
`success`、`error` 或 `rejected`：

```promql
sum by (endpoint) (rate(rustfs_operator_unauthenticated_requests_total[5m]))
```

启用 Prometheus Operator 集成：

```yaml
operator:
  serviceMonitor:
    enabled: true
  prometheusRule:
    enabled: true
```

## 11. 运维操作

### 修改 RustFS 镜像

```yaml
spec:
  image: rustfs/rustfs:v1.0.0
```

Operator 会 reconcile StatefulSet，并通过 Tenant condition 和 pool status 报告 rollout 状态。

### 修改存储容量

不要原地修改已有 pool 的 `volumeClaimTemplate` 存储请求、access mode 或 StorageClass；StatefulSet 模板不可变。需要扩容时，可按需新增 pool，并结合 RustFS decommission 和迁移流程操作。

### 重启 Tenant Pod

使用 Kubernetes 原生命令：

```bash
kubectl rollout restart statefulset -n <namespace> -l rustfs.tenant=<tenant>
kubectl rollout status statefulset -n <namespace> -l rustfs.tenant=<tenant>
```

### 轮换管理员凭据

更新引用的 Secret，然后重启 Tenant StatefulSet，让 Pod 读取新 Secret：

```bash
kubectl create secret generic rustfs-admin-creds \
  -n <namespace> \
  --from-literal=accesskey=<new-access-key> \
  --from-literal=secretkey=<new-secret-key> \
  --dry-run=client -o yaml | kubectl apply -f -

kubectl rollout restart statefulset -n <namespace> -l rustfs.tenant=<tenant>
```

## 12. 故障排查

### Tenant 处于 Blocked

```bash
kubectl describe tenant -n <namespace> <tenant>
kubectl get events -n <namespace> --sort-by=.lastTimestamp
kubectl logs -n rustfs-system \
  -l app.kubernetes.io/name=rustfs-operator,app.kubernetes.io/component=operator
```

常见 blocked reason：

| Reason | 检查项 |
|--------|--------|
| `InvalidTenantName` | Tenant 名称长度和 DNS-1035 格式。 |
| `InvalidPoolSpec` | Pool 数量、总卷数、pool 名称和不可变字段。 |
| `CredentialSecretNotFound` | Secret 是否存在于 Tenant namespace。 |
| `CredentialSecretMissingKey` | Secret 是否包含 `accesskey` 和 `secretkey`。 |
| `CredentialSecretInvalidEncoding` | 两个凭据值是否都是不含 NUL 字节的有效 UTF-8。 |
| `CredentialSecretTooShort` | 两个凭据值 trim 后是否都至少为 8 个 UTF-8 字节。 |
| `KmsSecretNotFound` / `KmsSecretMissingKey` | KMS Secret 是否存在，并包含必要 key，例如 Vault 的 `vault-token` 或 Local KMS 的 `masterKeySecretRef.key`。 |
| `CertManagerCrdMissing` / `CertManagerIssuerNotFound` | cert-manager 是否安装，issuer 是否存在。 |
| `InvalidWorkloadSecurityProfile` | 修正 seccomp 或 AppArmor profile 类型及其与 `localhostProfile` 的组合。 |
| `WorkloadSecurityIncompatible` | 对已知旧镜像进行升级，或使用兼容的 `Localhost` profile。对于无法验证的引用，应固定到已验证的 release tag；也可在验证后将 `operator.rustfs.com/runtime-default-image-ack` 设置为完全相同的实际镜像引用，并优先使用 digest。 |
| `StatefulSetUpdateValidationFailed` | 是否修改了不可变 StatefulSet 字段或 pool 形态字段。 |
| `ProvisioningFailed` | 检查 `status.provisioning`、policy ConfigMap、user Secret 和 RustFS 管理员凭据。 |

### Pod 没有 Ready

```bash
kubectl get pods -n <namespace> -l rustfs.tenant=<tenant>
kubectl describe pod -n <namespace> -l rustfs.tenant=<tenant>
kubectl logs -n <namespace> -l rustfs.tenant=<tenant>
```

重点检查 PVC 绑定、StorageClass、镜像拉取、node selector、toleration 和资源 request。

### 本地 erasure 盘必须使用不同物理磁盘

RustFS 要求每个本地 erasure endpoint 对应不同的物理磁盘。Operator 只会按
`volumesPerServer` 为每个卷创建 PVC；如果多个 PVC 落到同一块节点磁盘上，server
会以 `local erasure endpoints must use distinct physical disks` 退出。这属于存储拓扑
或 StorageClass 问题，不是 Operator provisioning 缺陷。应调整卷调度，或使用能提供
独立磁盘的 StorageClass。`RUSTFS_UNSAFE_BYPASS_DISK_CHECK=true` 是 RustFS 数据面的
逃生开关，Operator 不会自动注入。

### S3 API 不可访问

检查 Tenant S3 Service 和 endpoints：

```bash
kubectl get svc,endpoints -n <namespace> <tenant>-io
kubectl port-forward -n <namespace> svc/<tenant>-io 9000:9000
```

### Console 登录失败

Operator Console 登录失败时，检查 ServiceAccount token 和 Console 日志：

```bash
kubectl -n rustfs-system create token rustfs-operator-console --duration=24h
kubectl logs -n rustfs-system \
  -l app.kubernetes.io/name=rustfs-operator,app.kubernetes.io/component=console
```

RustFS Tenant Console 登录失败时，应使用 `spec.credsSecret` 或 RustFS 环境变量中配置的 Tenant 管理员凭据。

## 13. 最佳实践

- 生产环境使用 `spec.credsSecret` 或外部 Secret 管理系统。
- 开启 Kubernetes Secret at-rest encryption。
- 同一个 Tenant 内尽量使用同一性能等级的 StorageClass，除非你明确理解 RustFS 布局影响。
- 不要把一个 Tenant 内的多个 pool 当作冷热分层。
- 独立集群、独立管理边界或独立性能隔离应使用多个 Tenant。
- 生产环境 Operator Console 使用 HTTPS。
- 保持 `console.replicas=1`；Console 重启或升级后，用户需要重新登录。
- 仅在安装 Prometheus Operator 后启用 `ServiceMonitor` 和 `PrometheusRule`。
- Tenant YAML 可以进入版本控制，但不要提交明文 Secret 值。
- 优先查看 `status.conditions`，再进一步排查 StatefulSet 和 Pod。

## 13.1 COSI `preferredAccessKey`

使用 RustFS COSI 驱动（`rustfs.objectstorage.k8s.io`）时：

- 建议省略 `preferredAccessKey`，让每个 `BucketAccess` 从 COSI 授权名称（`ba-<UID>`）派生出唯一的账户 ID，与 Ceph COSI 的隔离方式保持一致。
- 如果设置了 `preferredAccessKey`（或 `accessKey`），该值必须在所有 `BucketAccess` 中唯一；不同申请复用同一个值会被拒绝并返回 `AlreadyExists`，避免凭据在其他工作负载不知情的情况下被轮换。
- 同一个 `BucketAccess` 的重复授权请求是幂等的，会返回相同的 Secret；驱动不会覆盖已有用户的密钥。

## 13.2 部署 COSI 驱动

RustFS COSI 驱动与 operator 共用同一个镜像（`./rustfs-cosi-driver`），但默认不会部署。它依赖集群中已安装的上游
[COSI CRD 与控制器](https://github.com/kubernetes-sigs/container-object-storage-interface)
（API 版本 `objectstorage.k8s.io/v1alpha1`）；chart 的 `cosiDriver.sidecar.image.tag` 默认对应
匹配的 sidecar 发行版本 `v0.2.2`。

RustFS 驱动 Deployment 与上游 controller/sidecar 镜像都是普通的非特权容器，其 Kubernetes 清单中
没有 `hostNetwork`、`hostPath`，也没有固定 UID 要求（上游镜像仅在 Dockerfile 中声明了非 root 用户，
并未写入 Pod spec，因此可以直接采用平台分配的 UID）。唯一与平台相关的步骤是启用本 chart 已有的
`openshift.enabled` 开关——它对本 chart 中所有 Deployment 的处理方式是一致的。以下结论基于对所依赖的
上游版本清单/Dockerfile 的静态分析，并未在真实 OpenShift 集群上做过冒烟测试，正式使用前请先在测试
项目中验证。

### 原生 Kubernetes

1. 在集群中安装上游 COSI CRD 与控制器（每个集群安装一次即可）：

   ```bash
   kubectl apply -k "github.com/kubernetes-sigs/container-object-storage-interface?ref=v0.2.2"
   ```

   这也会在 `default` 命名空间下创建控制器自己的 `ServiceAccount`（这是上游 kustomize 清单本身的限制，
   与本 chart 无关）。

2. 在 Helm chart 中启用驱动 Deployment：

   ```yaml
   cosiDriver:
     enabled: true
   ```

### OpenShift

1. 安装上游 COSI CRD 与控制器，步骤与上面完全相同——不需要额外绑定 SCC 或执行
   `oc adm policy` 命令；controller 和 sidecar 在默认的 `restricted-v2` SCC 下即可正常运行：

   ```bash
   oc apply -k "github.com/kubernetes-sigs/container-object-storage-interface?ref=v0.2.2"
   ```

2. 与本 chart 已有的 OpenShift 开关一起启用驱动 Deployment，这样 RustFS 驱动容器及与其共享 Pod 的
   sidecar 容器都会省略显式的 `securityContext`/`runAsUser`，交由 SCC 分配 Pod 的 UID：

   ```yaml
   openshift:
     enabled: true
   cosiDriver:
     enabled: true
   ```

无论哪种平台，这都会部署一个包含两个容器、共享 Unix socket 的 Deployment：RustFS 驱动
（Identity + Provisioner gRPC）和上游 `objectstorage-sidecar` 容器（负责监听
`BucketClaim`/`BucketAccess`）。同时会创建专用的 `ServiceAccount` 和 `ClusterRole`，覆盖两个容器所需的
Kubernetes API 权限（sidecar 需要 `objectstorage.k8s.io` 相关资源；驱动需要 `Secrets`/`ConfigMaps`
以存取凭据和所有权记录）。如需自行提供，可将 `cosiDriver.rbac.create` 或
`cosiDriver.serviceAccount.create` 设为 `false`。

### 创建一个桶

3. 创建 `driverName` 为 `rustfs.objectstorage.k8s.io`、`authenticationType` 为 `Key`（驱动仅支持这一种
   认证方式）的 `BucketClass` 和 `BucketAccessClass`，将 `endpoint`、`objectStoreUserSecretName`、
   `objectStoreUserSecretNamespace` 指向某个 Tenant 的 S3 端点及其管理员凭据 Secret。启用独立管理监听时，在
   `cosiDriver.managementEndpoints` 中使用 Class 的完整 S3 `endpoint` 作为键，并将条目中的 `endpoint` 设为管理地址。
   可选的 `caConfigMap` 对象以 `namespace` 和 `name` 指定管理端私有 CA。授予和撤销 IAM 权限都需要此映射。桶操作仍使用 Class 地址。
   若客户端使用其他 S3 端点
   （例如屏蔽管理 API 的公网 HTTPS ingress），可在 `BucketAccessClass` 上设置 `publicEndpoint`，
   它将代替 `endpoint` 写入凭据。然后创建引用它们的
   `BucketClaim` 和 `BucketAccess`，并显式设置 `spec.protocol: S3`——`objectstorage-sidecar`
   v0.2.2 会原样将该字段写入生成的凭据，并未实现 CRD 文档中所述“回退到桶支持的协议”的逻辑，省略该字段会
   导致协议值为空。完整示例（含消费生成 Secret 的工作负载 Pod）参见
   [examples/cosi-bucket-provisioning.yaml](../examples/cosi-bucket-provisioning.yaml)。
4. 当 `BucketAccess.status.accessGranted` 变为 `true` 后，`credentialsSecretName` 指定的 Secret
   会在该 `BucketAccess` 所在命名空间下生成——**并不是**扁平的键值对，而是单独一个键
   `BucketInfo`，其值是一段 JSON（这是 `objectstorage-sidecar` v0.2.2 自身的 Secret 格式，并非
   RustFS 驱动决定的）：

   ```json
   {
     "spec": {
       "bucketName": "<生成的 S3 桶名称>",
       "authenticationType": "Key",
       "secretS3": {
         "endpoint": "<BucketAccessClass 的 publicEndpoint 参数，未设置时为 endpoint>",
         "region": "<BucketClass 的 region 参数>",
         "accessKeyID": "<S3 access key>",
         "accessSecretKey": "<S3 secret key>"
       },
       "protocols": ["S3"]
     }
   }
   ```

   工作负载必须将该 Secret 挂载为文件并解析这段 JSON——由于只有一个键，`envFrom.secretRef`
   无法得到可直接使用的扁平环境变量。挂载并读取该文件的 Pod 示例参见
   [examples/cosi-bucket-provisioning.yaml](../examples/cosi-bucket-provisioning.yaml)。

## 14. 相关文档

- [项目 README](../README.md)
- [部署入口文档](../deploy/README.md)
- [Helm Chart README](../deploy/rustfs-operator/README.md)
- [Tenant 示例](../examples/README.md)
- [Console 前端 README](../console-web/README.md)
