// Copyright 2026 RustFS Team
// SPDX-License-Identifier: Apache-2.0

import { describe, expect, it } from "vitest"
import i18n from "./i18n"
import { parseSecurityId } from "./security-context"

describe("parseSecurityId", () => {
  it("treats whitespace-only input as unset and preserves explicit zero", () => {
    expect(parseSecurityId(" \t\n ")).toBeNull()
    expect(parseSecurityId(" 0 ")).toBe(0)
    expect(parseSecurityId(" 1.25e3 ")).toBe(1250)
  })

  it.each([
    ["en", "Security IDs must be whole numbers between 0 and 2147483647."],
    ["zh", "用户 ID 和组 ID 必须是 0 到 2147483647 之间的整数。"],
  ])("includes the maximum ID in the %s validation message", async (language, message) => {
    await i18n.changeLanguage(language)
    expect(() => parseSecurityId("2147483648")).toThrow(new RangeError(message))
  })
})
