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

"use client"

import { useState } from "react"
import { AlertDialog } from "radix-ui"
import { useTranslation } from "react-i18next"
import { Button } from "@/components/ui/button"
import { Spinner } from "@/components/ui/spinner"

type Tenant = { namespace: string; name: string }

interface TenantDeleteDialogProps {
  tenant: Tenant | null
  onClose: () => void
  onDelete: (namespace: string, name: string) => Promise<void>
  restoreFocus?: () => void
}

export function TenantDeleteDialog({ tenant, ...props }: TenantDeleteDialogProps) {
  if (!tenant) return null
  return <DeleteConfirmation key={tenant.namespace + "/" + tenant.name} tenant={tenant} {...props} />
}

function DeleteConfirmation({ tenant, onClose, onDelete, restoreFocus }: TenantDeleteDialogProps & { tenant: Tenant }) {
  const { t } = useTranslation()
  const [pending, setPending] = useState(false)
  const [error, setError] = useState("")

  async function submit() {
    if (pending) return
    setPending(true)
    setError("")
    try {
      await onDelete(tenant.namespace, tenant.name)
    } catch (cause) {
      const message = cause && typeof cause === "object" && "message" in cause ? cause.message : undefined
      setError(typeof message === "string" && message ? message : t("Delete failed"))
      setPending(false)
      return
    }
    onClose()
  }

  return (
    <AlertDialog.Root
      open
      onOpenChange={(open) => {
        if (!open && !pending) onClose()
      }}
    >
      <AlertDialog.Portal>
        <AlertDialog.Overlay className="fixed inset-0 z-50 bg-black/40" />
        <AlertDialog.Content
          className="fixed start-1/2 top-1/2 z-50 w-[calc(100%-2rem)] max-w-md -translate-x-1/2 -translate-y-1/2 border bg-popover p-6 text-popover-foreground shadow-lg"
          onEscapeKeyDown={(event) => {
            if (pending) event.preventDefault()
          }}
          onCloseAutoFocus={
            restoreFocus
              ? (event) => {
                  event.preventDefault()
                  restoreFocus()
                }
              : undefined
          }
        >
          <AlertDialog.Title className="font-heading text-xl font-semibold">{t("Delete Tenant")}</AlertDialog.Title>
          <AlertDialog.Description asChild>
            <div className="mt-3 space-y-2 text-sm">
              <p className="font-mono break-all">
                {tenant.namespace}/{tenant.name}
              </p>
              <p className="text-muted-foreground">{t("Delete this tenant? This cannot be undone.")}</p>
            </div>
          </AlertDialog.Description>
          {error && (
            <p role="alert" className="mt-4 break-words text-sm text-destructive">
              {error}
            </p>
          )}
          <div className="mt-6 flex flex-wrap justify-end gap-2">
            <AlertDialog.Cancel asChild>
              <Button type="button" variant="outline" disabled={pending}>
                {t("Cancel")}
              </Button>
            </AlertDialog.Cancel>
            <Button type="button" variant="destructive" disabled={pending} onClick={submit}>
              {pending && <Spinner className="size-4" />}
              {t("Delete Tenant")}
            </Button>
          </div>
        </AlertDialog.Content>
      </AlertDialog.Portal>
    </AlertDialog.Root>
  )
}
