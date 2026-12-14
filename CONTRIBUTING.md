# RustFS Development Guide

## Documentation map

- **This file (`CONTRIBUTING.md`)** — Authoritative for **code quality**, commit workflow, formatting, and alignment with `make pre-commit` and CI. When instructions conflict, prefer this file plus [`Makefile`](Makefile) and [`.github/workflows/ci.yml`](.github/workflows/ci.yml).

- **[`docs/DEVELOPMENT.md`](docs/DEVELOPMENT.md)** — Local environment setup (Kubernetes, kind, optional tools), IDE hints, and longer workflows. It **does not** redefine the quality gates above; run `make pre-commit` as the single local bar before pushing.

- **[`docs/DEVELOPMENT-NOTES.md`](docs/DEVELOPMENT-NOTES.md)** — Historical design notes and analysis sessions (not a normative spec). For current behavior, use the source tree, [`CHANGELOG.md`](CHANGELOG.md), and [`CLAUDE.md`](CLAUDE.md).

## 📋 Code Quality Requirements

Helm 3 must be on `PATH` for `cargo test --all` and `make pre-commit`: the Tenant
chart contract tests render the chart and verify its backends against Operator
Service generation. CI installs Helm before running these tests.

### 🔧 Code Formatting Rules

**MANDATORY**: All code must be properly formatted before committing. This project enforces strict formatting standards to maintain code consistency and readability.

#### Pre-commit Requirements

Before every commit, you **MUST** pass the same checks as `make pre-commit` (see below). In practice, the steps are:

1. **Format your code** (or rely on `make fmt-check` to fail if not formatted):

   ```bash
   cargo fmt --all
   ```

2. **Verify formatting**:

   ```bash
   cargo fmt --all --check
   ```

3. **Pass clippy checks**:

   ```bash
   cargo clippy --all-features -- -D warnings
   ```

4. **Run tests**:

   ```bash
   cargo test --all
   ```

5. **Console (frontend)** — from repo root:

   ```bash
   cd console-web && pnpm run lint
   cd console-web && pnpm run build
   cd console-web && pnpm run format:check
   ```

#### Quick Commands

Targets are defined in [`Makefile`](Makefile). Use these from the **repository root**:

```bash
# Format all Rust code
make fmt

# Check Rust formatting (no writes)
make fmt-check

# Clippy (Rust)
make clippy

# Rust tests
make test

# Frontend: ESLint + build + Prettier check (requires pnpm install in console-web/)
make console-lint
make console-build
make console-fmt-check

# Full gate before push (Rust + console-web): same as project / AGENTS.md rules
make pre-commit
```

Optional quick compile (not a separate `make` target):

```bash
cargo check --all-targets
```

The readiness and Pod annotation field-management tests and the rollout test use a real Kubernetes API and
are ignored by default. Run them against a disposable cluster with the current
Tenant CRD:

```bash
kind create cluster --name rustfs-readiness --kubeconfig /tmp/rustfs-readiness.kubeconfig
export KUBECONFIG=/tmp/rustfs-readiness.kubeconfig
export RUSTFS_READINESS_TEST_CONTEXT=kind-rustfs-readiness
kubectl --context "$RUSTFS_READINESS_TEST_CONTEXT" apply --server-side -f deploy/rustfs-operator/crds/tenant-crd.yaml
cargo test --lib readiness_ssa_live_preserves_values_ownership_and_external_fields -- --ignored
cargo test --lib pod_annotations_live_adopt_change_and_remove_manual_keys -- --ignored
docker pull python:3.12-slim
kind load docker-image python:3.12-slim --name rustfs-readiness
cargo test --lib readiness_rollout_live_updates_complete_templates -- --ignored
kind delete cluster --name rustfs-readiness
```

These tests create and delete isolated namespaces. The field-management test uses
zero-replica StatefulSets and checks
readiness timing ownership, manual configuration migration, and preservation of
external rollout policies and unrelated field ownership.

The rollout test uses two Python HTTP server Pods with `imagePullPolicy: Never`,
so `python:3.12-slim` must be available on every node. It submits readiness timing
and server configuration changes through the production update helper, observes
all stored StatefulSet templates and Pod events, and waits for both updated Pods
to become Ready without manual Pod deletion. It exercises `Parallel` and
`OrderedReady` policies with an external manager sharing the readiness timeout.
Neither test requires Operator or RustFS container images.

### 🔒 Git hooks (optional)

The repository does **not** ship a `make setup-hooks` target. To run checks automatically on `git commit`, add your own `.git/hooks/pre-commit` that invokes `make pre-commit` (or the individual commands above).

### 📝 Formatting Configuration

The project uses the following rustfmt configuration (defined in `rustfmt.toml`):

```toml
max_width = 130
fn_call_width = 90
single_line_let_else_max_width = 100
```

### 🚫 Commit Prevention

If your code doesn't meet the formatting requirements, CI or local checks will fail with clear messages.

Example output when formatting fails:

```
❌ Code formatting check failed!
💡 Please run 'cargo fmt --all' to format your code before committing.

🔧 Quick fix:
   cargo fmt --all
   git add .
   git commit
```

### 🔄 Development Workflow

1. **Make your changes**
2. **Format your code**: `make fmt` or `cargo fmt --all`
3. **Run pre-commit checks**: `make pre-commit`
4. **Commit your changes**: `git commit -m "your message"`
5. **Push to your branch**: `git push`

### 🛠️ IDE Integration

#### VS Code

Install the `rust-analyzer` extension and add to your `settings.json`:

```json
{
    "rust-analyzer.rustfmt.extraArgs": ["--config-path", "./rustfmt.toml"],
    "editor.formatOnSave": true,
    "[rust]": {
        "editor.defaultFormatter": "rust-lang.rust-analyzer"
    }
}
```

#### Other IDEs

Configure your IDE to:

- Use the project's `rustfmt.toml` configuration
- Format on save
- Run clippy checks

### ❗ Important Notes

- **Never bypass formatting checks** - they are there for a reason
- **CI and `make pre-commit`** should stay aligned; see [`Makefile`](Makefile) and [`.github/workflows/ci.yml`](.github/workflows/ci.yml)
- **Pull requests** may be rejected if checks fail
- **Consistent formatting** improves code readability and reduces merge conflicts

### 🆘 Troubleshooting

#### Formatting issues?

```bash
# Format all code
cargo fmt --all

# Check specific issues
cargo fmt --all --check --verbose
```

#### Clippy issues?

```bash
# See detailed clippy output
cargo clippy --all-targets --all-features -- -D warnings

# Fix automatically fixable issues
cargo clippy --fix --all-targets --all-features
```

---

Following these guidelines ensures high code quality and smooth collaboration across the RustFS project! 🚀
