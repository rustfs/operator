// Copyright 2026 RustFS Team
// SPDX-License-Identifier: Apache-2.0

"use client"

import { Dialog } from "radix-ui"
import { RiExternalLinkLine, RiFileCopyLine } from "@remixicon/react"
import { useTranslation } from "react-i18next"
import { toast } from "sonner"
import { Button } from "@/components/ui/button"
import { tenantServiceUrl, type TenantService } from "@/lib/tenant-services"

export function TenantConsoleDialog({
  namespace,
  service,
  onClose,
  restoreFocus,
}: {
  namespace: string
  service: TenantService
  onClose: () => void
  restoreFocus: () => void
}) {
  const { t } = useTranslation()
  const clusterUrl = tenantServiceUrl(namespace, service) + "/"
  const localUrl = `${service.protocol}://127.0.0.1:9001/`
  const command = `kubectl -n ${namespace} port-forward svc/${service.name} 9001:${service.port}`

  async function copyCommand() {
    try {
      await navigator.clipboard.writeText(command)
      toast.success(t("Command copied"))
    } catch {
      toast.error(t("Copy failed"))
    }
  }

  return (
    <Dialog.Root
      open
      onOpenChange={(open) => {
        if (!open) onClose()
      }}
    >
      <Dialog.Portal>
        <Dialog.Overlay className="fixed inset-0 z-50 bg-black/40" />
        <Dialog.Content
          className="fixed start-1/2 top-1/2 z-50 max-h-[calc(100dvh-2rem)] w-[calc(100%-2rem)] max-w-lg -translate-x-1/2 -translate-y-1/2 overflow-y-auto border bg-popover p-5 text-popover-foreground shadow-lg sm:p-6"
          onCloseAutoFocus={(event) => {
            event.preventDefault()
            restoreFocus()
          }}
        >
          <Dialog.Title className="font-heading text-xl font-semibold">{t("Open Console")}</Dialog.Title>
          <Dialog.Description className="mt-2 break-all font-mono text-sm text-muted-foreground">
            {namespace}/{service.name}
          </Dialog.Description>
          <div className="mt-5 space-y-2">
            <h2 className="font-semibold">{t("From the cluster network")}</h2>
            <a
              className="inline-flex items-center gap-1 break-all text-link hover:underline"
              href={clusterUrl}
              target="_blank"
              rel="noopener noreferrer"
            >
              {clusterUrl}
              <RiExternalLinkLine className="size-4 shrink-0" aria-hidden />
            </a>
          </div>
          <div className="mt-5 space-y-2 border-t pt-4">
            <h2 className="font-semibold">{t("From your computer")}</h2>
            <p className="text-sm text-muted-foreground">
              {t("Run this command in a terminal and keep it running before opening the local Console.")}
            </p>
            <div className="flex items-start gap-2 border bg-muted p-2">
              <code className="min-w-0 flex-1 break-all font-mono text-sm">{command}</code>
              <Button type="button" variant="ghost" size="icon-sm" onClick={copyCommand} aria-label={t("Copy command")}>
                <RiFileCopyLine aria-hidden />
              </Button>
            </div>
            <a
              className="inline-flex items-center gap-1 text-link hover:underline"
              href={localUrl}
              target="_blank"
              rel="noopener noreferrer"
            >
              {localUrl}
              <RiExternalLinkLine className="size-4" aria-hidden />
            </a>
          </div>
          <div className="mt-5 flex justify-end">
            <Dialog.Close asChild>
              <Button type="button" variant="outline">
                {t("Close")}
              </Button>
            </Dialog.Close>
          </div>
        </Dialog.Content>
      </Dialog.Portal>
    </Dialog.Root>
  )
}
