"use client"

import { useTranslation } from "react-i18next"
import { cn } from "@/lib/utils"

export function PageHeader({
  children,
  description,
  actions,
  count,
  className,
  sticky = true,
}: {
  children: React.ReactNode
  description?: React.ReactNode
  actions?: React.ReactNode
  count?: number
  className?: string
  sticky?: boolean
}) {
  const { t, i18n } = useTranslation()
  return (
    <header
      lang={i18n?.resolvedLanguage}
      className={cn(
        "flex min-w-0 flex-col justify-between gap-5 lg:flex-row lg:items-end",
        sticky && "lg:sticky lg:top-0 lg:z-10 lg:bg-background lg:py-2",
        className,
      )}
    >
      <div className="page-heading flex min-w-0 flex-wrap items-baseline gap-x-3 gap-y-2 [&>p]:w-full">
        {children}
        {count !== undefined && (
          <span className="font-mono text-sm tabular-nums text-muted-foreground" aria-label={`${t("Total")}: ${count}`}>
            {new Intl.NumberFormat(i18n?.resolvedLanguage).format(count)}
          </span>
        )}
        {description && <div className="w-full max-w-2xl text-sm text-muted-foreground">{description}</div>}
      </div>
      {actions && (
        <div className="page-actions flex min-w-0 flex-wrap items-center gap-2 lg:shrink-0 lg:justify-end">
          {actions}
        </div>
      )}
    </header>
  )
}
