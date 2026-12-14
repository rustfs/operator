# Bundled RustFS Prometheus rules

`rustfs-storage.yml` is vendored from
[`rustfs/rustfs`](https://github.com/rustfs/rustfs/tree/main/.docker/observability/prometheus-rules)
at revision `7d8ba2031224b3089eeded67a0d5bf4e60069d3e`.

The main dashboard in [`../dashboards`](../dashboards) queries these recording
rules. Always update the rules and the dashboards together, from the same RustFS
revision.
