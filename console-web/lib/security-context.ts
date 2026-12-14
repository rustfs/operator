// Copyright 2026 RustFS Team
// SPDX-License-Identifier: Apache-2.0

import i18next from "i18next"

// PodSecurityContextOverride uses the same inclusive limit for UID, GID, and fsGroup.
const MAX_SECURITY_ID = 2_147_483_647

export function parseSecurityId(input: string): number | null {
  const value = input.trim()
  if (value === "") return null

  const id = Number(value)
  // Number can round a fraction to an integer, including zero for very small exponents.
  const [coefficient, exponent = "0"] = value.toLowerCase().split("e")
  const [whole, fraction = ""] = coefficient.split(".")
  const decimalPosition = Math.max(0, whole.length + Number(exponent))
  const hasFraction = /[1-9]/.test((whole + fraction).slice(decimalPosition))
  if (!Number.isInteger(id) || id < 0 || id > MAX_SECURITY_ID || hasFraction) {
    throw new RangeError(i18next.t("Security IDs must be whole numbers between 0 and {max}.", { max: MAX_SECURITY_ID }))
  }
  return id
}
