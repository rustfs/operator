// Copyright 2026 RustFS Team
// SPDX-License-Identifier: Apache-2.0

import type { ServiceInfo } from "@/types/api"

export interface TenantService {
  name: string
  port: number
  protocol: "http" | "https"
}

const tenantServicePorts = {
  s3: { suffix: "io", portName: "rustfs", target: 9000 },
  console: { suffix: "console", portName: "console", target: 9001 },
} as const

export function getTenantService(
  tenant: string,
  services: ServiceInfo[],
  role: keyof typeof tenantServicePorts,
): TenantService | null {
  const { suffix, portName, target } = tenantServicePorts[role]
  const service = services.find((item) => item.name === `${tenant}-${suffix}`)
  if (!service) return null

  const port =
    service.ports.find((item) => item.name === "https-" + portName) ??
    service.ports.find((item) => item.name === "http-" + portName) ??
    service.ports.find(
      (item) => item.target_port === portName || item.target_port === String(target) || item.port === target,
    )
  if (!port) return null
  const tls = port.name.startsWith("https") || (!port.name.startsWith("http") && port.port === 443)
  return { name: service.name, port: port.port, protocol: tls ? "https" : "http" }
}

export function tenantServiceUrl(namespace: string, service: TenantService): string {
  return `${service.protocol}://${service.name}.${namespace}.svc:${service.port}`
}
