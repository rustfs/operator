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

import type { AnchorHTMLAttributes } from "react"
import { fireEvent, render, screen, waitFor, within } from "@testing-library/react"
import { beforeEach, describe, expect, it, vi } from "vitest"

import * as api from "@/lib/api"
import i18n from "@/lib/i18n"
import TenantsListPage from "./page"

type LinkProps = AnchorHTMLAttributes<HTMLAnchorElement> & { href: string; prefetch?: boolean }

const navigation = vi.hoisted(() => ({ push: vi.fn() }))

vi.mock("next/link", () => ({
  default: ({ children, href, prefetch: _prefetch, ...props }: LinkProps) => (
    <a href={href} {...props}>
      {children}
    </a>
  ),
}))

vi.mock("next/navigation", () => ({
  useRouter: () => ({ push: navigation.push }),
}))

vi.mock("sonner", () => ({
  toast: { error: vi.fn(), success: vi.fn(), warning: vi.fn() },
}))

vi.mock("@/lib/api", () => ({
  listNamespaces: vi.fn().mockResolvedValue({ namespaces: [] }),
  listTenantStateCounts: vi.fn().mockResolvedValue({ total: 0 }),
  listTenantStateCountsByNamespace: vi.fn().mockResolvedValue({ total: 0 }),
  listTenants: vi.fn().mockResolvedValue({ tenants: [] }),
  listTenantsByNamespace: vi.fn().mockResolvedValue({ tenants: [] }),
  getTenant: vi.fn(),
  listPools: vi.fn(),
  deleteTenant: vi.fn(),
}))

describe("TenantsListPage", () => {
  const tenant = {
    name: "photos",
    namespace: "storage",
    state: "Ready",
    pools: [{ name: "main", servers: 4, volumes_per_server: 1 }],
    created_at: null,
  }
  beforeEach(async () => {
    await i18n.changeLanguage("en")
    vi.clearAllMocks()
    vi.mocked(api.listTenants).mockResolvedValue({ tenants: [] })
    vi.mocked(api.listTenantStateCounts).mockResolvedValue({ total: 0 })
    vi.mocked(api.listNamespaces).mockResolvedValue({ namespaces: [] })
  })

  it("opens namespace management from the namespace filter", async () => {
    render(<TenantsListPage />)

    fireEvent.pointerDown(screen.getByRole("button", { name: "All Namespaces" }), { button: 0, ctrlKey: false })
    fireEvent.click(await screen.findByRole("menuitem", { name: "Manage Namespaces" }))

    expect(navigation.push).toHaveBeenCalledWith("/?tab=namespaces#cluster")
  })

  it("shows the page title, tenant count and creation link without filters", async () => {
    vi.mocked(api.listTenantStateCounts).mockResolvedValue([
      { state: "Ready", count: 4 },
      { state: "Degraded", count: 2 },
    ])
    render(<TenantsListPage />)

    expect(screen.getByRole("heading", { level: 1, name: "Tenants" })).not.toHaveClass("sr-only")
    expect(await screen.findByLabelText("Total: 6")).toBeInTheDocument()
    expect(screen.getByRole("link", { name: "Create Tenant" })).toHaveAttribute("href", "/tenants/new")
    expect(await screen.findByText("No tenants yet. Create one to get started.")).toBeInTheDocument()
  })

  it("filters by tenant state and clears filters from an empty result", async () => {
    vi.mocked(api.listTenantStateCounts).mockResolvedValue({ total: 3, Ready: 3 })
    render(<TenantsListPage />)
    fireEvent.pointerDown(screen.getByRole("button", { name: "All States" }), { button: 0, ctrlKey: false })
    expect(await screen.findByRole("menuitemradio", { name: "All States: 3" })).toHaveAttribute("aria-checked", "true")
    fireEvent.click(screen.getByRole("menuitemradio", { name: "Ready: 3" }))
    expect(await screen.findByText("No tenants match the current filters.")).toBeInTheDocument()
    expect(api.listTenants).toHaveBeenLastCalledWith({ state: "Ready" })
    expect(screen.getByRole("button", { name: "Ready" })).toBeInTheDocument()

    fireEvent.click(screen.getByRole("button", { name: "Clear filters" }))
    expect(await screen.findByText("No tenants yet. Create one to get started.")).toBeInTheDocument()
    expect(api.listTenants).toHaveBeenLastCalledWith(undefined)
  })

  it("returns to all states from the state menu", async () => {
    vi.mocked(api.listTenantStateCounts).mockResolvedValue({ total: 2, Degraded: 2 })
    render(<TenantsListPage />)
    fireEvent.pointerDown(screen.getByRole("button", { name: "All States" }), { button: 0, ctrlKey: false })
    fireEvent.click(await screen.findByRole("menuitemradio", { name: "Degraded: 2" }))
    fireEvent.pointerDown(await screen.findByRole("button", { name: "Degraded" }), { button: 0, ctrlKey: false })
    expect(await screen.findByRole("menuitemradio", { name: "Degraded: 2" })).toHaveAttribute("aria-checked", "true")
    fireEvent.click(screen.getByRole("menuitemradio", { name: "All States: 2" }))
    expect(await screen.findByRole("button", { name: "All States" })).toBeInTheDocument()
    expect(api.listTenants).toHaveBeenLastCalledWith(undefined)
  })

  it("shows a retryable list error without reporting an empty cluster", async () => {
    vi.mocked(api.listTenants).mockRejectedValueOnce(new Error("Service unavailable"))
    render(<TenantsListPage />)

    expect(await screen.findByRole("alert")).toHaveTextContent("Service unavailable")
    expect(screen.queryByText("No tenants yet. Create one to get started.")).not.toBeInTheDocument()
    fireEvent.click(screen.getByRole("button", { name: "Retry" }))
    expect(await screen.findByText("No tenants yet. Create one to get started.")).toBeInTheDocument()
    expect(api.listTenants).toHaveBeenCalledTimes(2)
  })

  it("shows the Console service and port-forward command after metadata loads", async () => {
    vi.mocked(api.listTenants).mockResolvedValue({ tenants: [tenant] })
    vi.mocked(api.getTenant).mockResolvedValueOnce({
      ...tenant,
      conditions: [],
      next_actions: [],
      image: null,
      mount_path: null,
      services: [
        {
          name: "photos-hl",
          service_type: "ClusterIP",
          ports: [{ name: "http-rustfs", port: 9000, target_port: "9000" }],
        },
        {
          name: "photos-io",
          service_type: "ClusterIP",
          ports: [{ name: "http-rustfs", port: 9000, target_port: "9000" }],
        },
        {
          name: "photos-console",
          service_type: "ClusterIP",
          ports: [
            { name: "metrics", port: 8888, target_port: "metrics" },
            { name: "https", port: 443, target_port: "console" },
          ],
        },
      ],
      status_summary: {
        current_state: "Ready",
        ready: true,
        reconciling: false,
        degraded: false,
        primary_reason: null,
        primary_message: null,
        observed_generation: null,
        stale: false,
        next_actions: [],
      },
    })
    let resolvePools!: () => void
    vi.mocked(api.listPools).mockReturnValueOnce(
      new Promise((resolve) => {
        resolvePools = () => resolve({ pools: [] })
      }),
    )
    render(<TenantsListPage />)
    const table = await screen.findByRole("table", { name: "Tenants" })
    const trigger = within(table).getByRole("button", { name: "Actions for storage/photos" })
    fireEvent.pointerDown(trigger, { button: 0, ctrlKey: false })
    const action = await screen.findByRole("menuitem", { name: "Open Console" })
    expect(action).toHaveAttribute("aria-disabled", "true")
    resolvePools()
    await waitFor(() => expect(action).not.toHaveAttribute("aria-disabled", "true"))
    fireEvent.click(action)
    const dialog = await screen.findByRole("dialog", { name: "Open Console" })
    const access = within(dialog)
    expect(access.getByRole("link", { name: /photos-console.storage.svc/ })).toHaveAttribute(
      "href",
      "https://photos-console.storage.svc:443/",
    )
    expect(access.getByRole("link", { name: /127.0.0.1/ })).toHaveAttribute("href", "https://127.0.0.1:9001/")
    expect(access.getByText("kubectl -n storage port-forward svc/photos-console 9001:443")).toBeVisible()
    fireEvent.click(access.getByRole("button", { name: "Close" }))
    await waitFor(() => expect(trigger).toHaveFocus())
    expect(within(table).getByText("http://photos-io.storage.svc:9000")).toBeInTheDocument()
  })

  it("includes the tenant namespace and name in the Chinese action label", async () => {
    await i18n.changeLanguage("zh")
    vi.mocked(api.listTenants).mockResolvedValue({ tenants: [tenant] })
    render(<TenantsListPage />)
    const table = await screen.findByRole("table")
    expect(within(table).getByRole("button", { name: "storage/photos 的操作" })).toBeInTheDocument()
  })

  it("allows the row menu to reopen after cancelling a deletion", async () => {
    vi.mocked(api.listTenants).mockResolvedValue({ tenants: [tenant] })
    render(<TenantsListPage />)
    const table = await screen.findByRole("table", { name: "Tenants" })
    const trigger = within(table).getByRole("button", { name: "Actions for storage/photos" })
    fireEvent.pointerDown(trigger, { button: 0, ctrlKey: false })
    fireEvent.click(await screen.findByRole("menuitem", { name: "Delete" }))
    const dialog = await screen.findByRole("alertdialog")
    fireEvent.click(within(dialog).getByRole("button", { name: "Cancel" }))
    await waitFor(() => {
      expect(screen.queryByRole("alertdialog")).not.toBeInTheDocument()
      expect(document.body.style.pointerEvents).not.toBe("none")
    })
    fireEvent.pointerDown(trigger, { button: 0, ctrlKey: false })
    expect(await screen.findByRole("menuitem", { name: "View Details" })).toBeVisible()
    expect(api.deleteTenant).not.toHaveBeenCalled()
  })

  it("keeps resource details and actions in the desktop table and mobile list", async () => {
    vi.mocked(api.listTenants).mockResolvedValue({ tenants: [tenant] })
    vi.mocked(api.getTenant).mockRejectedValue(new Error("Metrics unavailable"))
    render(<TenantsListPage />)

    const table = await screen.findByRole("table", { name: "Tenants" })
    const mobile = screen.getByRole("list", { name: "Tenants" })
    for (const view of [table, mobile]) {
      expect(within(view).getByRole("link", { name: "photos" })).toHaveAttribute(
        "href",
        "/tenants/detail?namespace=storage&name=photos",
      )
      expect(within(view).getByRole("button", { name: "Actions for storage/photos" })).toBeInTheDocument()
      for (const field of ["Replicas", "Version", "Total Capacity", "Endpoint", "Created"]) {
        expect(within(view).getByText(field)).toBeInTheDocument()
      }
    }
    fireEvent.pointerDown(within(mobile).getByRole("button", { name: "Actions for storage/photos" }), {
      button: 0,
      ctrlKey: false,
    })
    const menu = await screen.findByRole("menu")
    for (const name of ["View Details", "Edit", "Copy Name", "Open Console", "Delete"]) {
      expect(within(menu).getByRole("menuitem", { name })).toBeInTheDocument()
    }
    fireEvent.click(within(menu).getByRole("menuitem", { name: "Delete" }))
    const confirmation = await screen.findByRole("alertdialog", { name: "Delete Tenant" })
    expect(confirmation).toHaveTextContent("storage/photos")
    expect(api.deleteTenant).not.toHaveBeenCalled()
    fireEvent.click(within(confirmation).getByRole("button", { name: "Delete Tenant" }))
    await waitFor(() => expect(api.deleteTenant).toHaveBeenCalledWith("storage", "photos"))
    await waitFor(() => expect(screen.queryByRole("alertdialog")).not.toBeInTheDocument())
  })
})
