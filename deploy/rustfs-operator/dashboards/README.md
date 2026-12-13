# Bundled RustFS Grafana dashboards

The JSON files in this directory are vendored from
[`rustfs/rustfs`](https://github.com/rustfs/rustfs/tree/main/.docker/observability/grafana/dashboards)
at revision `7d8ba2031224b3089eeded67a0d5bf4e60069d3e`.

Keep the filenames stable because the Helm template uses them for ConfigMap names
and data keys. When updating the dashboards, copy all JSON files from the same
RustFS revision and run the chart tests before changing the source revision above.

The main dashboard queries the recording rules in
[`../prometheus-rules`](../prometheus-rules). Update both directories together,
from the same RustFS revision.
