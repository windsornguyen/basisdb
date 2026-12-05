//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

import { afterEach, expect, test, vi } from 'vitest'
import { CatalogNotPublished, listTables } from './catalog'

afterEach(() => vi.unstubAllGlobals())

test('an empty catalog is a successful discovery', async () => {
  vi.stubGlobal('fetch', vi.fn().mockResolvedValue(Response.json([])))
  await expect(listTables(new AbortController().signal)).resolves.toEqual([])
})

test.each([404, 403, 503])('classifies HTTP %i from catalog discovery', async (status) => {
  vi.stubGlobal('fetch', vi.fn().mockResolvedValue(new Response(null, { status })))
  const request = listTables(new AbortController().signal)
  if (status === 404) await expect(request).rejects.toBeInstanceOf(CatalogNotPublished)
  else await expect(request).rejects.toThrow(`Table catalog unavailable (HTTP ${status})`)
})
