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

import { fireEvent, render, screen, waitFor, within } from "@testing-library/react"
import { describe, expect, it, vi } from "vitest"
import { TenantDeleteDialog } from "./tenant-delete-dialog"

vi.mock("react-i18next", () => ({ useTranslation: () => ({ t: (key: string) => key }) }))

const tenant = { namespace: "finance", name: "archive" }

describe("TenantDeleteDialog", () => {
  it("names the target and allows cancellation without submitting", () => {
    const onDelete = vi.fn()
    const onClose = vi.fn()
    render(<TenantDeleteDialog tenant={tenant} onDelete={onDelete} onClose={onClose} />)
    const dialog = within(screen.getByRole("alertdialog", { name: "Delete Tenant" }))
    expect(dialog.getByText("finance/archive")).toBeVisible()
    fireEvent.click(dialog.getByRole("button", { name: "Cancel" }))
    expect(onClose).toHaveBeenCalledOnce()
    expect(onDelete).not.toHaveBeenCalled()
  })

  it("keeps the dialog open after a failure so the same tenant can be retried", async () => {
    const onDelete = vi.fn().mockRejectedValueOnce({ message: "Permission denied" }).mockResolvedValue(undefined)
    const onClose = vi.fn()
    render(<TenantDeleteDialog tenant={tenant} onDelete={onDelete} onClose={onClose} />)
    const submit = screen.getByRole("button", { name: "Delete Tenant" })
    fireEvent.click(submit)
    expect(submit).toBeDisabled()
    expect(await screen.findByRole("alert")).toHaveTextContent("Permission denied")
    expect(onClose).not.toHaveBeenCalled()
    fireEvent.click(submit)
    await waitFor(() => expect(onClose).toHaveBeenCalledOnce())
    expect(onDelete).toHaveBeenLastCalledWith("finance", "archive")
  })
})
