// Copyright 2026 RustFS Team
// SPDX-License-Identifier: Apache-2.0

import { fireEvent, render, screen, waitFor } from "@testing-library/react"
import { beforeEach, describe, expect, it, vi } from "vitest"

import * as api from "@/lib/api"
import { TenantDetailClient } from "./tenant-detail-client"

vi.mock("next/navigation", () => ({ useRouter: () => ({ push: vi.fn() }) }))
vi.mock("react-i18next", () => ({
  useTranslation: () => ({ t: (key: string) => key, i18n: { resolvedLanguage: "en" } }),
}))
vi.mock("sonner", () => ({ toast: { success: vi.fn(), error: vi.fn() } }))

vi.mock("@/lib/api", () => ({
  getTenant: vi.fn(),
  listPools: vi.fn().mockResolvedValue({ pools: [] }),
  listPods: vi.fn().mockResolvedValue({ pods: [] }),
  getSecurityContext: vi.fn(),
  updateSecurityContext: vi.fn().mockResolvedValue({ success: true, message: "" }),
}))

describe("tenant SecurityContext form", () => {
  beforeEach(() => {
    vi.clearAllMocks()
    vi.mocked(api.getTenant).mockResolvedValue({
      name: "photos",
      namespace: "storage",
      state: "Ready",
      conditions: [],
      next_actions: [],
      pools: [],
      services: [],
      image: null,
      mount_path: null,
      created_at: null,
      status_summary: {
        current_state: "Ready",
        ready: true,
        reconciling: false,
        degraded: false,
        stale: false,
        observed_generation: null,
        primary_reason: null,
        primary_message: null,
        next_actions: [],
      },
    })
    vi.mocked(api.getSecurityContext).mockResolvedValue({
      runAsUser: 10001,
      runAsGroup: 10002,
      fsGroup: 10003,
      runAsNonRoot: true,
      effectiveRunAsNonRoot: true,
      operatorDefaultsDelegated: false,
    })
  })

  it.each([
    { field: "runAsUser", previous: "10001", entered: "1.25e3", expected: 1250 },
    { field: "runAsGroup", previous: "10002", entered: "", expected: null },
    { field: "fsGroup", previous: "10003", entered: "0", expected: 0 },
    { field: "runAsUser", previous: "10001", entered: "2147483647", expected: 2147483647 },
  ])("submits only $field with value $expected", async ({ previous, entered, field, expected }) => {
    render(<TenantDetailClient namespace="storage" name="photos" initialTab="security" />)
    const input = await screen.findByDisplayValue(previous)
    fireEvent.change(input, { target: { value: entered } })
    fireEvent.click(screen.getByRole("button", { name: "Save" }))

    await waitFor(() =>
      expect(api.updateSecurityContext).toHaveBeenCalledExactlyOnceWith("storage", "photos", { [field]: expected }),
    )
    await screen.findByRole("button", { name: "Save" })
  })

  it.each(["2147483648", "9007199254740993", "1e-400"])(
    "keeps invalid ID %s for correction without submitting",
    async (entered) => {
      render(<TenantDetailClient namespace="storage" name="photos" initialTab="security" />)
      const input = await screen.findByDisplayValue("10001")
      fireEvent.change(input, { target: { value: entered } })
      fireEvent.click(screen.getByRole("button", { name: "Save" }))

      expect(api.updateSecurityContext).not.toHaveBeenCalled()
      expect(screen.getByDisplayValue(entered)).toBe(input)
      expect(screen.getByDisplayValue("10002")).toBeVisible()
      expect(screen.getByDisplayValue("10003")).toBeVisible()
    },
  )
})
