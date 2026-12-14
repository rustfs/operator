"use client"

import { useEffect, useState, type ReactNode } from "react"
import i18n from "@/lib/i18n"

export function I18nProvider({ children }: { children: ReactNode }) {
  const [ready, setReady] = useState(false)

  useEffect(() => {
    const updateDocumentLanguage = () => {
      document.documentElement.lang = i18n.resolvedLanguage || "en"
    }
    updateDocumentLanguage()
    i18n.on("languageChanged", updateDocumentLanguage)
    queueMicrotask(() => setReady(true))
    return () => {
      i18n.off("languageChanged", updateDocumentLanguage)
    }
  }, [])

  if (!ready) return null

  return <>{children}</>
}
