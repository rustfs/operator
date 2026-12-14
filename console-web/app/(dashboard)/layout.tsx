"use client"

import { Suspense, useEffect, useState } from "react"
import Image from "next/image"
import Link from "next/link"
import { usePathname, useSearchParams } from "next/navigation"
import { useTranslation } from "react-i18next"
import { Dialog } from "radix-ui"
import {
  RiCloseLine,
  RiDashboardLine,
  RiGithubLine,
  RiLogoutBoxLine,
  RiMenuLine,
  RiSideBarLine,
  RiServerLine,
  RiTwitterXLine,
  RiUser3Line,
} from "@remixicon/react"

import { AuthGuard } from "@/components/auth-guard"
import { LanguageSwitcher } from "@/components/language-switcher"
import { ThemeSwitcher } from "@/components/theme-switcher"
import { Button } from "@/components/ui/button"
import { DropdownMenu, DropdownMenuContent, DropdownMenuItem, DropdownMenuTrigger } from "@/components/ui/dropdown-menu"
import { useAuth } from "@/contexts/auth-context"
import { config } from "@/lib/config"
import { routes } from "@/lib/routes"
import { cn } from "@/lib/utils"

const navItems = [
  { href: routes.dashboard, icon: RiDashboardLine, labelKey: "Dashboard" },
  { href: routes.tenants, icon: RiServerLine, labelKey: "Tenants" },
]
const GITHUB_URL = "https://github.com/rustfs/operator"
const X_URL = "https://x.com/rustfsofficial"

function isNavItemActive(pathname: string, href: string) {
  return pathname === href || (href !== routes.dashboard && pathname.startsWith(href + "/"))
}

function TenantBreadcrumb() {
  const params = useSearchParams()
  const namespace = params.get("namespace")
  const name = params.get("name")
  if (!namespace || !name) return null
  return (
    <>
      <span aria-hidden="true">/</span>
      <span className="min-w-0 truncate" title={namespace}>
        {namespace}
      </span>
      <span aria-hidden="true">/</span>
      <span className="min-w-0 truncate font-medium text-foreground" title={name} aria-current="page">
        {name}
      </span>
    </>
  )
}

function Breadcrumb({ pathname }: { pathname: string }) {
  const { t } = useTranslation()
  const path = pathname.replace(/\/$/, "")
  const isTenantDetail = path === routes.tenants + "/detail"
  const isNewTenant = path === routes.tenantNew
  return (
    <nav aria-label={t("Breadcrumb")} className="flex min-w-0 items-center gap-2 text-sm text-muted-foreground">
      {isTenantDetail || isNewTenant ? (
        <>
          <Link href={routes.tenants} prefetch={false} className="shrink-0 hover:text-link">
            {t("Tenants")}
          </Link>
          {isNewTenant ? (
            <>
              <span aria-hidden="true">/</span>
              <span className="truncate text-foreground" aria-current="page">
                {t("Create Tenant")}
              </span>
            </>
          ) : (
            <Suspense fallback={null}>
              <TenantBreadcrumb />
            </Suspense>
          )}
        </>
      ) : (
        <span className="truncate text-foreground" aria-current="page">
          {t(isNavItemActive(path, routes.tenants) ? "Tenants" : "Dashboard")}
        </span>
      )}
    </nav>
  )
}

function SidebarNavigation({
  pathname,
  onNavigate,
  showExternalLinks = false,
  collapsed = false,
}: {
  pathname: string
  onNavigate?: () => void
  showExternalLinks?: boolean
  collapsed?: boolean
}) {
  const { t } = useTranslation()

  return (
    <div className="flex h-full flex-col bg-sidebar text-sidebar-foreground">
      <div className={cn("flex h-16 items-center", collapsed ? "justify-center" : "px-4")}>
        <Link
          href={routes.dashboard}
          prefetch={false}
          aria-label={t("RustFS Operator Console")}
          className="inline-flex min-w-0 items-center gap-2"
          onClick={onNavigate}
        >
          <Image
            src={config.basePath + (collapsed ? "/logo-symbol.svg" : "/logo.svg")}
            width={collapsed ? 24 : 112}
            height={24}
            alt=""
            className="h-auto shrink-0 dark:hidden"
          />
          <Image
            src={config.basePath + (collapsed ? "/logo-symbol-dark.svg" : "/logo-dark.svg")}
            width={collapsed ? 24 : 112}
            height={24}
            alt=""
            className="hidden h-auto shrink-0 dark:block"
          />
          {!collapsed && <span className="text-xs text-muted-foreground">Operator</span>}
        </Link>
      </div>
      <nav className="flex flex-col gap-0.5 px-2" aria-label={t("Navigation")}>
        {navItems.map((item) => {
          const Icon = item.icon
          const active = isNavItemActive(pathname, item.href)
          return (
            <Link
              key={item.href}
              href={item.href}
              prefetch={false}
              onClick={onNavigate}
              aria-label={t(item.labelKey)}
              title={collapsed ? t(item.labelKey) : undefined}
              aria-current={active ? "page" : undefined}
              className={cn(
                "relative flex min-h-11 items-center gap-3 px-3 text-sm transition-colors focus-visible:outline-2 focus-visible:outline-ring lg:min-h-8",
                collapsed && "justify-center px-0",
                active
                  ? "bg-selection font-semibold text-link before:absolute before:inset-y-2 before:start-0 before:w-0.5 before:bg-primary"
                  : "text-sidebar-foreground/70 hover:bg-sidebar-accent hover:text-sidebar-accent-foreground",
              )}
            >
              <Icon className="size-4 shrink-0" />
              {!collapsed && t(item.labelKey)}
            </Link>
          )
        })}
      </nav>
      {showExternalLinks && (
        <div className="mt-auto border-t border-sidebar-border p-2">
          <Button asChild variant="ghost" className="h-11 w-full justify-start gap-3 px-2.5">
            <Link href={GITHUB_URL} prefetch={false} target="_blank" rel="noopener noreferrer">
              <RiGithubLine className="size-4" />
              GitHub
            </Link>
          </Button>
          <Button asChild variant="ghost" className="h-11 w-full justify-start gap-3 px-2.5">
            <Link href={X_URL} prefetch={false} target="_blank" rel="noopener noreferrer">
              <RiTwitterXLine className="size-4" />X
            </Link>
          </Button>
        </div>
      )}
    </div>
  )
}

export default function DashboardLayout({ children }: { children: React.ReactNode }) {
  const { t } = useTranslation()
  const { logout } = useAuth()
  const pathname = usePathname()
  const [mobileNavigationOpen, setMobileNavigationOpen] = useState(false)
  const [collapsed, setCollapsed] = useState(false)

  useEffect(() => {
    const desktopMediaQuery = window.matchMedia("(min-width: 1024px)")
    const closeMobileNavigation = (event: MediaQueryListEvent) => {
      if (event.matches) setMobileNavigationOpen(false)
    }

    desktopMediaQuery.addEventListener("change", closeMobileNavigation)
    return () => desktopMediaQuery.removeEventListener("change", closeMobileNavigation)
  }, [])

  return (
    <AuthGuard>
      <div className="flex h-dvh overflow-hidden">
        <aside
          id="desktop-navigation"
          className={cn(
            "hidden h-full shrink-0 overflow-hidden border-r border-sidebar-border lg:block",
            collapsed ? "w-14" : "w-56",
          )}
        >
          <SidebarNavigation pathname={pathname} collapsed={collapsed} />
        </aside>
        <div className="flex min-w-0 flex-1 flex-col overflow-hidden">
          <header className="flex h-16 shrink-0 items-center justify-between gap-2 border-b border-border bg-background px-4 sm:px-8 xl:px-10">
            <div className="flex min-w-0 flex-1 items-center gap-2 sm:gap-3">
              <Button
                type="button"
                variant="ghost"
                size="icon-sm"
                className="hidden lg:inline-flex"
                aria-controls="desktop-navigation"
                aria-expanded={!collapsed}
                aria-label={t(collapsed ? "Expand navigation" : "Collapse navigation")}
                onClick={() => setCollapsed(!collapsed)}
              >
                <RiSideBarLine className="size-4" />
              </Button>
              <Dialog.Root open={mobileNavigationOpen} onOpenChange={setMobileNavigationOpen}>
                <Dialog.Trigger asChild>
                  <Button
                    variant="ghost"
                    size="icon"
                    className="-ml-1 size-11 lg:hidden"
                    aria-label={t("Open navigation")}
                  >
                    <RiMenuLine className="size-5" />
                  </Button>
                </Dialog.Trigger>
                <Dialog.Portal>
                  <Dialog.Overlay className="fixed inset-0 z-50 bg-black/40" />
                  <Dialog.Content className="fixed inset-y-0 left-0 z-50 w-72 max-w-[85vw] border-r border-sidebar-border bg-sidebar shadow-xl outline-none">
                    <Dialog.Title className="sr-only">{t("Navigation")}</Dialog.Title>
                    <Dialog.Description className="sr-only">{t("Primary navigation")}</Dialog.Description>
                    <Dialog.Close asChild>
                      <Button
                        variant="ghost"
                        size="icon"
                        className="absolute right-2 top-2 z-10 size-11"
                        aria-label={t("Close navigation")}
                      >
                        <RiCloseLine className="size-5" />
                      </Button>
                    </Dialog.Close>
                    <SidebarNavigation
                      pathname={pathname}
                      onNavigate={() => setMobileNavigationOpen(false)}
                      showExternalLinks
                    />
                  </Dialog.Content>
                </Dialog.Portal>
              </Dialog.Root>
              <Breadcrumb pathname={pathname} />
            </div>
            <div className="flex shrink-0 items-center gap-1">
              <LanguageSwitcher />
              <ThemeSwitcher />
              <div className="hidden items-center gap-1 sm:flex">
                <Button asChild variant="ghost" size="icon-sm" aria-label="GitHub">
                  <Link href={GITHUB_URL} prefetch={false} target="_blank" rel="noopener noreferrer">
                    <RiGithubLine className="size-4" />
                  </Link>
                </Button>
                <Button asChild variant="ghost" size="icon-sm" aria-label="X">
                  <Link href={X_URL} prefetch={false} target="_blank" rel="noopener noreferrer">
                    <RiTwitterXLine className="size-4" />
                  </Link>
                </Button>
              </div>
              <DropdownMenu>
                <DropdownMenuTrigger asChild>
                  <Button variant="outline" size="icon-sm" className="size-11 sm:size-7" aria-label={t("User menu")}>
                    <RiUser3Line className="size-4" />
                  </Button>
                </DropdownMenuTrigger>
                <DropdownMenuContent align="end" className="w-40">
                  <DropdownMenuItem onSelect={logout}>
                    <RiLogoutBoxLine className="me-2 size-4" />
                    {t("Logout")}
                  </DropdownMenuItem>
                </DropdownMenuContent>
              </DropdownMenu>
            </div>
          </header>
          <main className="min-w-0 flex-1 overflow-auto bg-muted/20">
            <div className="mx-auto w-full min-w-0 max-w-[1600px] px-4 py-6 sm:px-8 sm:py-8 xl:px-10">{children}</div>
          </main>
        </div>
      </div>
    </AuthGuard>
  )
}
