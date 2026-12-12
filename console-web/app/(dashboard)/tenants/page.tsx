"use client"

import { useEffect, useMemo, useRef, useState } from "react"
import { useRouter } from "next/navigation"
import Link from "next/link"
import { useTranslation } from "react-i18next"
import { toast } from "sonner"
import { RiAddLine, RiArrowDownSLine, RiSearchLine } from "@remixicon/react"
import { Page } from "@/components/page"
import { PageHeader } from "@/components/page-header"
import { TenantDeleteDialog } from "@/components/tenant-delete-dialog"
import { Button } from "@/components/ui/button"
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuRadioGroup,
  DropdownMenuRadioItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu"
import { Input } from "@/components/ui/input"
import { Spinner } from "@/components/ui/spinner"
import { TenantResults, type TenantMeta } from "./tenant-results"
import { getTenantService, tenantServiceUrl } from "@/lib/tenant-services"
import * as api from "@/lib/api"
import type { ApiError } from "@/lib/api-client"
import { routes } from "@/lib/routes"
import { STATUS_THEME } from "@/lib/status-theme"
import { normalizeTenantLifecycleState } from "@/lib/tenant-state"
import { cn, parseSizeToBytes, formatBinaryBytes } from "@/lib/utils"
import type { TenantLifecycleState, TenantListItem, TenantStateCountsResponse } from "@/types/api"

const ALL_NAMESPACES = "__all__"
const TENANT_STATES: TenantLifecycleState[] = ["Ready", "Reconciling", "Blocked", "Degraded", "NotReady", "Unknown"]
const EMPTY_STATE_COUNTS: Record<TenantLifecycleState, number> = {
  Ready: 0,
  Reconciling: 0,
  Blocked: 0,
  Updating: 0,
  Degraded: 0,
  NotReady: 0,
  Unknown: 0,
}

function makeTenantKey(namespace: string, name: string): string {
  return `${namespace}/${name}`
}

const normalizeTenantState = normalizeTenantLifecycleState

function parseStateCounts(payload: TenantStateCountsResponse): Record<TenantLifecycleState, number> {
  const result: Record<TenantLifecycleState, number> = { ...EMPTY_STATE_COUNTS }
  const append = (state: string, count: number) => {
    if (!Number.isFinite(count) || count < 0) return
    const normalizedState = normalizeTenantState(state)
    result[normalizedState] += Math.trunc(count)
  }

  if (Array.isArray(payload)) {
    for (const item of payload) {
      if (item && typeof item === "object" && typeof item.state === "string" && typeof item.count === "number") {
        append(item.state, item.count)
      }
    }
    return result
  }

  if (typeof payload === "object" && payload != null) {
    const obj = payload as Record<string, unknown>
    const countsMap =
      obj.counts && typeof obj.counts === "object" && !Array.isArray(obj.counts)
        ? (obj.counts as Record<string, unknown>)
        : null
    if (countsMap) {
      for (const [state, value] of Object.entries(countsMap)) {
        if (typeof value === "number") append(state, value)
      }
      return result
    }

    const listLike = Array.isArray(obj.state_counts) ? obj.state_counts : Array.isArray(obj.counts) ? obj.counts : null

    if (listLike) {
      for (const item of listLike) {
        if (item && typeof item === "object") {
          const row = item as Record<string, unknown>
          if (typeof row.state === "string" && typeof row.count === "number") {
            append(row.state, row.count)
          }
        }
      }
      return result
    }

    for (const [state, value] of Object.entries(obj)) {
      if (state === "total") continue
      if (typeof value === "number") append(state, value)
    }
  }

  return result
}

function extractTotal(payload: TenantStateCountsResponse, counts: Record<TenantLifecycleState, number>): number {
  if (typeof payload === "object" && payload != null) {
    const obj = payload as Record<string, unknown>
    if (typeof obj.total === "number" && obj.total >= 0) {
      return Math.trunc(obj.total)
    }
  }
  return Object.values(counts).reduce((sum, count) => sum + count, 0)
}

function getVersionFromImage(image: string | null): string {
  if (!image) return "-"
  const index = image.lastIndexOf(":")
  if (index === -1 || index === image.length - 1) return image
  return image.slice(index + 1)
}

function LoadError({ title, message, retry }: { title: string; message: string; retry: () => void }) {
  const { t } = useTranslation()
  return (
    <div
      role="alert"
      className="flex flex-wrap items-center justify-between gap-3 border border-destructive/30 bg-destructive/5 p-4 text-sm"
    >
      <div>
        <p className="font-medium">{title}</p>
        {message && message !== title && <p className="mt-1 break-words text-muted-foreground">{message}</p>}
      </div>
      <Button type="button" size="sm" variant="outline" onClick={retry}>
        {t("Retry")}
      </Button>
    </div>
  )
}

export default function TenantsListPage() {
  const router = useRouter()
  const { t } = useTranslation()
  const [tenants, setTenants] = useState<TenantListItem[]>([])
  const [tenantMeta, setTenantMeta] = useState<Record<string, TenantMeta>>({})
  const [stateCounts, setStateCounts] = useState<Record<TenantLifecycleState, number> | null>(null)
  const [totalCount, setTotalCount] = useState<number>()
  const [namespaces, setNamespaces] = useState<string[]>([])
  const [selectedNamespace, setSelectedNamespace] = useState<string>(ALL_NAMESPACES)
  const [selectedState, setSelectedState] = useState<TenantLifecycleState | null>(null)
  const [searchText, setSearchText] = useState("")
  const [loading, setLoading] = useState(true)
  const [metaLoading, setMetaLoading] = useState(false)
  const [deleteTarget, setDeleteTarget] = useState<TenantListItem | null>(null)
  const [listError, setListError] = useState<string | null>(null)
  const [countsError, setCountsError] = useState<string | null>(null)
  const [namespaceError, setNamespaceError] = useState<string | null>(null)
  const deleteTrigger = useRef<HTMLButtonElement | null>(null)
  const createLink = useRef<HTMLAnchorElement>(null)
  const loadSeq = useRef(0)
  const countSeq = useRef(0)

  const loadNamespaces = async () => {
    setNamespaceError(null)
    try {
      const res = await api.listNamespaces()
      setNamespaces(Array.from(new Set(res.namespaces.map((item) => item.name))).sort())
    } catch (e) {
      const err = e as ApiError
      setNamespaceError(err.message || t("Failed to load namespaces"))
    }
  }

  const loadStateCounts = async (namespace: string) => {
    const currentSeq = ++countSeq.current
    setCountsError(null)
    setStateCounts(null)
    setTotalCount(undefined)
    try {
      const res =
        namespace === ALL_NAMESPACES
          ? await api.listTenantStateCounts()
          : await api.listTenantStateCountsByNamespace(namespace)
      if (currentSeq !== countSeq.current) return
      const counts = parseStateCounts(res)
      setStateCounts(counts)
      setTotalCount(extractTotal(res, counts))
    } catch (e) {
      if (currentSeq !== countSeq.current) return
      const err = e as ApiError
      setCountsError(err.message || t("Failed to load tenant state counts"))
    }
  }

  const load = async (namespace: string, state: TenantLifecycleState | null) => {
    setLoading(true)
    setListError(null)
    const currentSeq = ++loadSeq.current

    try {
      const params = state ? { state } : undefined
      const res =
        namespace === ALL_NAMESPACES
          ? await api.listTenants(params)
          : await api.listTenantsByNamespace(namespace, params)
      if (currentSeq !== loadSeq.current) return
      setTenants(res.tenants)

      setTenantMeta({})
      if (res.tenants.length === 0) return
      setMetaLoading(true)
      setLoading(false)
      const metaEntries = await Promise.all(
        res.tenants.map(async (tenant) => {
          const key = makeTenantKey(tenant.namespace, tenant.name)
          const [detailResult, poolResult] = await Promise.allSettled([
            api.getTenant(tenant.namespace, tenant.name),
            api.listPools(tenant.namespace, tenant.name),
          ])
          const details = detailResult.status === "fulfilled" ? detailResult.value : null
          const pools = poolResult.status === "fulfilled" ? poolResult.value?.pools : null
          const services = details?.services ?? []
          const s3Service = getTenantService(tenant.name, services, "s3")
          const replicas = pools
            ? pools.reduce((sum, pool) => sum + pool.replicas, 0)
            : tenant.pools.reduce((sum, pool) => sum + pool.servers, 0)
          const capacityBytes = pools?.reduce((sum, pool) => {
            const oneVolume = parseSizeToBytes(pool.volume_size)
            return sum + (oneVolume ?? 0) * pool.total_volumes
          }, 0)
          return [
            key,
            {
              replicas: replicas || null,
              version: getVersionFromImage(details?.image ?? null),
              capacity: capacityBytes ? formatBinaryBytes(capacityBytes) : "-",
              endpoint: s3Service ? tenantServiceUrl(tenant.namespace, s3Service) : "-",
              consoleService: getTenantService(tenant.name, services, "console"),
            },
          ] as const
        }),
      )

      if (currentSeq !== loadSeq.current) return
      setTenantMeta(Object.fromEntries(metaEntries))
    } catch (e) {
      const err = e as ApiError
      if (currentSeq === loadSeq.current) setListError(err.message || t("Failed to load tenants"))
    } finally {
      if (currentSeq === loadSeq.current) {
        setLoading(false)
        setMetaLoading(false)
      }
    }
  }

  useEffect(() => {
    loadNamespaces()
  }, []) // eslint-disable-line react-hooks/exhaustive-deps -- run once on mount

  useEffect(() => {
    loadStateCounts(selectedNamespace)
  }, [selectedNamespace]) // eslint-disable-line react-hooks/exhaustive-deps -- reload state counts when namespace changes

  useEffect(() => {
    load(selectedNamespace, selectedState)
  }, [selectedNamespace, selectedState]) // eslint-disable-line react-hooks/exhaustive-deps -- reload when filters change

  const filteredTenants = useMemo(() => {
    const keyword = searchText.trim().toLowerCase()
    if (!keyword) return tenants

    return tenants.filter((tenant) => {
      const key = makeTenantKey(tenant.namespace, tenant.name)
      const meta = tenantMeta[key]
      return [
        tenant.name,
        tenant.namespace,
        normalizeTenantState(tenant.state),
        meta?.version ?? "",
        meta?.endpoint ?? "",
        meta?.capacity ?? "",
      ]
        .join(" ")
        .toLowerCase()
        .includes(keyword)
    })
  }, [searchText, tenantMeta, tenants])

  const namespaceOptions = useMemo(() => {
    const fromTenants = tenants.map((item) => item.namespace)
    const merged = Array.from(new Set([...namespaces, ...fromTenants]))
    return merged.sort()
  }, [namespaces, tenants])

  const hasFilters = Boolean(searchText.trim() || selectedState || selectedNamespace !== ALL_NAMESPACES)

  const clearFilters = () => {
    setSearchText("")
    setSelectedState(null)
    setSelectedNamespace(ALL_NAMESPACES)
  }

  const handleDelete = async (namespace: string, name: string) => {
    await api.deleteTenant(namespace, name)
    toast.success(t("Tenant deleted"))
    void load(selectedNamespace, selectedState)
    void loadStateCounts(selectedNamespace)
  }

  return (
    <Page>
      <PageHeader
        count={totalCount}
        actions={
          <Button asChild>
            <Link ref={createLink} href={routes.tenantNew} prefetch={false}>
              <RiAddLine />
              {t("Create Tenant")}
            </Link>
          </Button>
        }
      >
        <h1>{t("Tenants")}</h1>
      </PageHeader>

      <div className="space-y-3">
        <div className="grid grid-cols-2 gap-2 sm:grid-cols-[minmax(0,1fr)_auto_auto]">
          <div className="relative col-span-2 min-w-0 sm:col-span-1">
            <RiSearchLine
              aria-hidden
              className="pointer-events-none absolute start-3 top-1/2 size-4 -translate-y-1/2 text-muted-foreground"
            />
            <Input
              type="search"
              aria-label={t("Search by name, namespace or endpoint...")}
              value={searchText}
              onChange={(event) => setSearchText(event.target.value)}
              placeholder={t("Search by name, namespace or endpoint...")}
              className="w-full ps-9"
            />
          </div>
          <DropdownMenu>
            <DropdownMenuTrigger asChild>
              <Button
                type="button"
                variant="outline"
                className="min-h-11 min-w-0 justify-between gap-2 sm:min-h-0 sm:max-w-64"
              >
                <span className="truncate">
                  {selectedNamespace === ALL_NAMESPACES ? t("All Namespaces") : selectedNamespace}
                </span>
                <RiArrowDownSLine aria-hidden />
              </Button>
            </DropdownMenuTrigger>
            <DropdownMenuContent align="end" className="min-w-52 max-w-[min(22rem,calc(100vw-2rem))]">
              <DropdownMenuRadioGroup value={selectedNamespace} onValueChange={setSelectedNamespace}>
                <DropdownMenuRadioItem value={ALL_NAMESPACES}>{t("All Namespaces")}</DropdownMenuRadioItem>
                {namespaceOptions.map((namespace) => (
                  <DropdownMenuRadioItem key={namespace} value={namespace}>
                    <span className="min-w-0 break-all whitespace-normal">{namespace}</span>
                  </DropdownMenuRadioItem>
                ))}
              </DropdownMenuRadioGroup>
              <DropdownMenuSeparator />
              <DropdownMenuItem onSelect={() => router.push(`${routes.dashboard}?tab=namespaces#cluster`)}>
                {t("Manage Namespaces")}
              </DropdownMenuItem>
            </DropdownMenuContent>
          </DropdownMenu>
          <DropdownMenu>
            <DropdownMenuTrigger asChild>
              <Button type="button" variant="outline" className="min-h-11 min-w-0 justify-between gap-2 sm:min-h-0">
                <span className="truncate">{selectedState ? t(selectedState) : t("All States")}</span>
                <RiArrowDownSLine aria-hidden />
              </Button>
            </DropdownMenuTrigger>
            <DropdownMenuContent align="end" className="min-w-48">
              <DropdownMenuRadioGroup
                aria-label={t("State")}
                value={selectedState ?? "all"}
                onValueChange={(value) => setSelectedState(TENANT_STATES.find((state) => state === value) ?? null)}
              >
                {[null, ...TENANT_STATES].map((state) => {
                  const label = state ? t(state) : t("All States")
                  const count = (state ? stateCounts?.[state] : totalCount) ?? "—"
                  return (
                    <DropdownMenuRadioItem
                      key={state ?? "all"}
                      value={state ?? "all"}
                      aria-label={`${label}: ${count}`}
                      className="min-h-11 sm:min-h-0"
                    >
                      {state && <span aria-hidden className={cn("size-1.5 rounded-full", STATUS_THEME[state].dot)} />}
                      <span>{label}</span>
                      <span className="ms-auto font-mono text-muted-foreground tabular-nums">{count}</span>
                    </DropdownMenuRadioItem>
                  )
                })}
              </DropdownMenuRadioGroup>
            </DropdownMenuContent>
          </DropdownMenu>
        </div>
        {namespaceError !== null && (
          <LoadError title={t("Failed to load namespaces")} message={namespaceError} retry={loadNamespaces} />
        )}
        {countsError !== null && (
          <LoadError
            title={t("Failed to load tenant state counts")}
            message={countsError}
            retry={() => loadStateCounts(selectedNamespace)}
          />
        )}
      </div>

      {listError !== null ? (
        <LoadError
          title={t("Failed to load tenants")}
          message={listError}
          retry={() => load(selectedNamespace, selectedState)}
        />
      ) : loading || (metaLoading && filteredTenants.length === 0) ? (
        <div
          role="status"
          className="flex items-center justify-center gap-2 border bg-card py-12 text-sm text-muted-foreground"
        >
          <Spinner />
          {t(loading ? "Loading..." : "Loading tenant metrics...")}
        </div>
      ) : filteredTenants.length === 0 ? (
        <div role="status" className="space-y-3 border bg-card px-4 py-12 text-center text-sm text-muted-foreground">
          <p>
            {hasFilters ? t("No tenants match the current filters.") : t("No tenants yet. Create one to get started.")}
          </p>
          {hasFilters && (
            <Button type="button" variant="outline" onClick={clearFilters}>
              {t("Clear filters")}
            </Button>
          )}
        </div>
      ) : (
        <TenantResults
          tenants={filteredTenants}
          metadata={tenantMeta}
          loadingMetadata={metaLoading}
          onDelete={(tenant, trigger) => {
            deleteTrigger.current = trigger
            setDeleteTarget(tenant)
          }}
        />
      )}
      <TenantDeleteDialog
        tenant={deleteTarget}
        onClose={() => setDeleteTarget(null)}
        onDelete={handleDelete}
        restoreFocus={() => {
          const trigger = deleteTrigger.current
          if (trigger?.isConnected && trigger.getClientRects().length) trigger.focus()
          else createLink.current?.focus()
        }}
      />
    </Page>
  )
}
