//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

export type SqlTable = {
  name: string
  kind: 'rows' | 'documents'
  columns: { name: string; data_type: string }[]
}

export class CatalogNotPublished extends Error {
  constructor() {
    super('This node does not publish a table list.')
  }
}

export async function listTables(signal: AbortSignal): Promise<SqlTable[]> {
  const response = await fetch('/v1/tables', { signal })
  if (response.status === 404) throw new CatalogNotPublished()
  if (!response.ok) {
    throw new Error(`Table catalog unavailable (HTTP ${response.status})`)
  }
  if (!response.headers.get('Content-Type')?.startsWith('application/json')) {
    throw new Error('Expected a JSON table catalog from /v1/tables')
  }
  return (await response.json()) as SqlTable[]
}
