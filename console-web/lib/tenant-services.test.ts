// Copyright 2026 RustFS Team
// SPDX-License-Identifier: Apache-2.0

import { describe, expect, it } from "vitest"
import { getTenantService } from "./tenant-services"

const consolePort = { name: "http-console", port: 9001, target_port: "9001" }
const dataPort = { name: "http-rustfs", port: 9000, target_port: "9000" }

describe("getTenantService", () => {
  it("finds the tenant Console independently of service and port order", () => {
    expect(
      getTenantService(
        "photos",
        [
          { name: "photos-hl", service_type: "ClusterIP", ports: [dataPort] },
          { name: "photos-console", service_type: "ClusterIP", ports: [dataPort, consolePort] },
        ],
        "console",
      ),
    ).toEqual({ name: "photos-console", port: 9001, protocol: "http" })
  })

  it("uses the exposed service port and the Console port's declared protocol", () => {
    expect(
      getTenantService(
        "photos",
        [
          {
            name: "photos-console",
            service_type: "ClusterIP",
            ports: [{ name: "https-console", port: 9443, target_port: "9001" }],
          },
        ],
        "console",
      ),
    ).toEqual({ name: "photos-console", port: 9443, protocol: "https" })
  })

  it("selects the named S3 service port when the Console and headless services are listed first", () => {
    const services = [
      { name: "photos-console", service_type: "ClusterIP", ports: [consolePort] },
      { name: "photos-hl", service_type: "ClusterIP", ports: [dataPort] },
      {
        name: "photos-io",
        service_type: "ClusterIP",
        ports: [consolePort, { name: "https-rustfs", port: 9000, target_port: "9000" }],
      },
    ]
    expect(getTenantService("photos", services, "s3")).toEqual({ name: "photos-io", port: 9000, protocol: "https" })
    expect(getTenantService("photos", services.slice(0, 2), "s3")).toBeNull()
  })

  it("returns no route when the tenant's Console service or its port is missing", () => {
    expect(
      getTenantService(
        "photos",
        [
          { name: "other-console", service_type: "ClusterIP", ports: [consolePort] },
          { name: "photos-console", service_type: "ClusterIP", ports: [dataPort] },
        ],
        "console",
      ),
    ).toBeNull()
  })
})
