//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

import { createClient } from '@connectrpc/connect'
import { createConnectTransport } from '@connectrpc/connect-web'
import { AdminService } from './gen/basisdb/admin/v1/admin_pb'
import { KvService } from './gen/basisdb/kv/v1/kv_pb'
import { createWriter } from './writes'

const transport = createConnectTransport({
  baseUrl: window.location.origin,
  useBinaryFormat: false,
  defaultTimeoutMs: 10_000,
})

export const api = createClient(KvService, transport)
export const readMembership = createClient(AdminService, transport).membership

export type SqlTable = {
  name: string
  kind: 'rows' | 'documents'
  columns: { name: string; data_type: string }[]
}

export async function listTables(signal: AbortSignal): Promise<SqlTable[]> {
  const response = await fetch('/v1/tables', { signal })
  if (!response.ok || !response.headers.get('Content-Type')?.startsWith('application/json')) {
    throw new Error(`Table catalog unavailable (HTTP ${response.status})`)
  }
  return (await response.json()) as SqlTable[]
}

export const writer = createWriter(api)

export function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : 'Request failed'
}

export function formatBytes(bytes: bigint): string {
  if (bytes < 1024n) return `${bytes} B`
  if (bytes < 1024n * 1024n)
    return `${Number(bytes) / 1024 < 10 ? (Number(bytes) / 1024).toFixed(1) : Math.round(Number(bytes) / 1024)} KiB`
  return `${(Number(bytes) / (1024 * 1024)).toFixed(1)} MiB`
}
