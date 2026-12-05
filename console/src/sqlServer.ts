//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

import type { IncomingMessage, ServerResponse } from 'node:http'
import { text } from 'node:stream/consumers'
import pg from 'pg'
import type { SqlReply, SqlResult } from './sql'

const maxRequestBytes = 64 * 1024
const maxDisplayedRows = 200

export function sqlEndpoint(execute: (sql: string) => Promise<SqlResult[]>) {
  return async (request: IncomingMessage, response: ServerResponse) => {
    function send(status: number, body: SqlReply) {
      response
        .writeHead(status, { 'Content-Type': 'application/json', 'Cache-Control': 'no-store' })
        .end(JSON.stringify(body))
    }

    if (request.method !== 'POST') {
      response.setHeader('Allow', 'POST')
      return send(405, { error: 'Use POST to run a query' })
    }

    const { host, origin } = request.headers
    const port = request.socket.localPort
    if (
      request.socket.localAddress !== '127.0.0.1' ||
      (host !== `127.0.0.1:${port}` && host !== `localhost:${port}`) ||
      origin !== `http://${host}`
    ) {
      return send(403, { error: 'Run SQL from the local console' })
    }

    if (request.headers['content-type'] !== 'application/json') {
      return send(415, { error: 'Send the query as JSON' })
    }

    const length = Number(request.headers['content-length'])
    if (!Number.isSafeInteger(length)) {
      return send(411, { error: 'A content length is required' })
    }
    if (length > maxRequestBytes) {
      return send(413, { error: 'Query request exceeds 64 KiB' })
    }

    let body: unknown
    try {
      body = JSON.parse(await text(request))
    } catch {
      return send(400, { error: 'Invalid JSON query request' })
    }
    if (
      !body ||
      typeof body !== 'object' ||
      !('sql' in body) ||
      typeof body.sql !== 'string' ||
      !body.sql.trim()
    ) {
      return send(400, { error: 'Enter a SQL statement' })
    }

    try {
      send(200, { results: await execute(body.sql) })
    } catch (error) {
      if (error instanceof pg.DatabaseError) {
        return send(422, { error: `${error.code} · ${error.message}` })
      }
      send(502, {
        error:
          'The SQL connection failed before a result was received. Check the local SQL listener.',
      })
    }
  }
}

export function connectSql(port: number, token: string) {
  return async (sql: string): Promise<SqlResult[]> => {
    // Each run gets its own session. Closing it keeps session state out of later runs.
    const client = new pg.Client({
      host: '127.0.0.1',
      port,
      user: 'basisdb',
      database: 'basisdb',
      password: async () => token,
      ssl: false,
      connectionTimeoutMillis: 3_000,
      query_timeout: 30_000,
    })
    try {
      await client.connect()
      const reply = await client.query<SqlResult['rows'][number]>({
        text: sql,
        rowMode: 'array',
        // Postgres text preserves exact integers, decimals, and duplicate column names.
        types: { getTypeParser: () => (value: string) => value },
      })
      const results: pg.QueryResult<SqlResult['rows'][number]>[] = Array.isArray(reply)
        ? reply
        : [reply]
      return results.map((result) => ({
        command: result.command,
        columns: result.fields.map((field) => field.name),
        rows: result.rows.slice(0, maxDisplayedRows),
        rowCount: result.fields.length ? result.rows.length : result.rowCount,
      }))
    } finally {
      await client.end()
    }
  }
}
