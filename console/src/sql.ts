//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

export const sqlPath = '/api/sql'

export type SqlResult = {
  command: string
  columns: string[]
  rows: (string | null)[][]
  rowCount: number | null
}

export type SqlReply = { results: SqlResult[] } | { error: string }
