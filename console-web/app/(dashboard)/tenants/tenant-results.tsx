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

import Link from "next/link"
import { useRef, useState } from "react"
import { useTranslation } from "react-i18next"
import { toast } from "sonner"
import {
  RiDeleteBinLine,
  RiExternalLinkLine,
  RiEyeLine,
  RiFileCopyLine,
  RiMore2Line,
  RiPencilLine,
} from "@remixicon/react"

import { Button } from "@/components/ui/button"
import { TenantConsoleDialog } from "@/components/tenant-console-dialog"
import type { TenantService } from "@/lib/tenant-services"
import {
  DropdownMenu,
  DropdownMenuTrigger,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
} from "@/components/ui/dropdown-menu"
import { Spinner } from "@/components/ui/spinner"
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table"
import { routes } from "@/lib/routes"
import { STATUS_THEME } from "@/lib/status-theme"
import { normalizeTenantLifecycleState } from "@/lib/tenant-state"
import type { TenantListItem } from "@/types/api"

export interface TenantMeta {
  replicas: number | null
  version: string
  capacity: string
  endpoint: string
  consoleService: TenantService | null
}

const detailColumns = ["Replicas", "Version", "Total Capacity", "Endpoint", "Created"] as const

function TenantActions({
  tenant,
  consoleService,
  onDelete,
}: {
  tenant: TenantListItem
  consoleService?: TenantService | null
  onDelete: (tenant: TenantListItem, trigger: HTMLButtonElement | null) => void
}) {
  const { t } = useTranslation()
  const [consoleOpen, setConsoleOpen] = useState(false)
  const openingDialog = useRef(false)
  const trigger = useRef<HTMLButtonElement>(null)
  const detailHref = routes.tenantDetail(tenant.namespace, tenant.name)
  const copyName = async () => {
    try {
      await navigator.clipboard.writeText(tenant.name)
      toast.success(t("Name copied"))
    } catch {
      toast.error(t("Copy failed"))
    }
  }
  const openConsole = () => {
    if (!consoleService) {
      toast.warning(t("Tenant Console service is unavailable"))
      return
    }
    openingDialog.current = true
    setConsoleOpen(true)
  }

  return (
    <>
      <DropdownMenu modal={false}>
        <DropdownMenuTrigger asChild>
          <Button
            ref={trigger}
            variant="ghost"
            size="icon-sm"
            aria-label={t("Actions for {name}", { name: `${tenant.namespace}/${tenant.name}` })}
          >
            <RiMore2Line />
          </Button>
        </DropdownMenuTrigger>
        <DropdownMenuContent
          align="end"
          className="w-44"
          onCloseAutoFocus={(event) => {
            if (openingDialog.current) event.preventDefault()
            openingDialog.current = false
          }}
        >
          <DropdownMenuItem asChild>
            <Link href={detailHref} prefetch={false}>
              <RiEyeLine />
              {t("View Details")}
            </Link>
          </DropdownMenuItem>
          <DropdownMenuItem asChild>
            <Link href={`${detailHref}&tab=yaml&editable=1`} prefetch={false}>
              <RiPencilLine />
              {t("Edit")}
            </Link>
          </DropdownMenuItem>
          <DropdownMenuItem onSelect={copyName}>
            <RiFileCopyLine />
            {t("Copy Name")}
          </DropdownMenuItem>
          <DropdownMenuItem disabled={consoleService === undefined} onSelect={openConsole}>
            <RiExternalLinkLine />
            {t("Open Console")}
          </DropdownMenuItem>
          <DropdownMenuSeparator />
          <DropdownMenuItem
            variant="destructive"
            onSelect={() => {
              openingDialog.current = true
              onDelete(tenant, trigger.current)
            }}
          >
            <RiDeleteBinLine />
            {t("Delete")}
          </DropdownMenuItem>
        </DropdownMenuContent>
      </DropdownMenu>
      {consoleOpen && consoleService && (
        <TenantConsoleDialog
          namespace={tenant.namespace}
          service={consoleService}
          onClose={() => setConsoleOpen(false)}
          restoreFocus={() => trigger.current?.focus()}
        />
      )}
    </>
  )
}

export function TenantResults({
  tenants,
  metadata,
  loadingMetadata,
  onDelete,
}: {
  tenants: TenantListItem[]
  metadata: Record<string, TenantMeta>
  loadingMetadata: boolean
  onDelete: (tenant: TenantListItem, trigger: HTMLButtonElement | null) => void
}) {
  const { t, i18n } = useTranslation()
  const rows = tenants.map((tenant) => {
    const key = `${tenant.namespace}/${tenant.name}`
    const meta = metadata[key]
    const state = normalizeTenantLifecycleState(tenant.state)
    return {
      key,
      namespace: tenant.namespace,
      name: (
        <Link
          href={routes.tenantDetail(tenant.namespace, tenant.name)}
          prefetch={false}
          className="font-medium text-link hover:underline"
        >
          {tenant.name}
        </Link>
      ),
      status: (
        <span className={`inline-flex items-center gap-1.5 border px-2 py-0.5 text-xs ${STATUS_THEME[state].badge}`}>
          <span aria-hidden className={`size-1.5 rounded-full ${STATUS_THEME[state].dot}`} />
          {t(state)}
        </span>
      ),
      details: [
        meta?.replicas ?? "—",
        meta?.version ?? "—",
        meta?.capacity ?? "—",
        meta?.endpoint ?? "—",
        tenant.created_at ? new Date(tenant.created_at).toLocaleDateString(i18n.resolvedLanguage) : "—",
      ],
      actions: <TenantActions tenant={tenant} consoleService={meta?.consoleService} onDelete={onDelete} />,
    }
  })

  return (
    <div className="min-w-0 border bg-card">
      <div className="workspace-table hidden lg:block">
        <Table aria-label={t("Tenants")}>
          <TableHeader>
            <TableRow>
              {["Name", "Namespace", "Status", ...detailColumns, "Actions"].map((column) => (
                <TableHead
                  key={column}
                  scope="col"
                  className={column === "Actions" ? "sticky end-0 bg-card text-end" : undefined}
                >
                  {t(column)}
                </TableHead>
              ))}
            </TableRow>
          </TableHeader>
          <TableBody>
            {rows.map((row) => (
              <TableRow key={row.key}>
                <TableCell>
                  <div className="max-w-44 whitespace-normal wrap-anywhere">{row.name}</div>
                </TableCell>
                <TableCell>
                  <div className="max-w-40 whitespace-normal wrap-anywhere">{row.namespace}</div>
                </TableCell>
                <TableCell>{row.status}</TableCell>
                {row.details.map((value, index) => (
                  <TableCell
                    key={detailColumns[index]}
                    className="max-w-64 truncate text-muted-foreground"
                    title={String(value)}
                  >
                    {value}
                  </TableCell>
                ))}
                <TableCell className="sticky end-0 bg-card text-end">{row.actions}</TableCell>
              </TableRow>
            ))}
          </TableBody>
        </Table>
      </div>
      <ul aria-label={t("Tenants")} className="divide-y lg:hidden">
        {rows.map((row) => (
          <li key={row.key} className="space-y-2 p-4">
            <div className="flex items-start justify-between gap-2">
              <div className="min-w-0 space-y-1">
                <div className="break-all text-sm">{row.name}</div>
                <p className="break-all text-xs text-muted-foreground">
                  {t("Namespace")}: {row.namespace}
                </p>
              </div>
              <div className="flex shrink-0 items-center gap-1">
                {row.status}
                {row.actions}
              </div>
            </div>
            <details className="text-xs">
              <summary className="w-fit cursor-pointer py-2 text-muted-foreground focus-visible:outline-ring">
                {t("Details")}
              </summary>
              <dl className="grid gap-2 border-t pt-3">
                {row.details.map((value, index) => (
                  <div key={detailColumns[index]} className="grid grid-cols-[minmax(5rem,2fr)_3fr] gap-2">
                    <dt className="text-muted-foreground">{t(detailColumns[index])}</dt>
                    <dd className="min-w-0 break-all">{value}</dd>
                  </div>
                ))}
              </dl>
            </details>
          </li>
        ))}
      </ul>
      {loadingMetadata && (
        <div role="status" className="flex items-center gap-2 border-t px-4 py-2 text-xs text-muted-foreground">
          <Spinner className="size-3.5" />
          {t("Loading tenant metrics...")}
        </div>
      )}
    </div>
  )
}
