//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

import { createServer } from 'node:http'
import { afterEach, beforeEach, expect, test, vi } from 'vitest'
import { sqlEndpoint } from './sqlServer'

const results = [
  { command: 'SELECT', columns: ['n', 'n'], rows: [['9007199254740993', null]], rowCount: 1 },
]
const execute = vi.fn(async (_sql: string) => results)
const server = createServer(sqlEndpoint(execute))
let origin: string

beforeEach(async () => {
  execute.mockClear()
  await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve))
  const address = server.address()
  if (!address || typeof address === 'string') throw new Error('Expected a TCP listener')
  origin = `http://127.0.0.1:${address.port}`
})

afterEach(async () => {
  await new Promise<void>((resolve, reject) =>
    server.close((error) => (error ? reject(error) : resolve())),
  )
})

function post(body: string, requestOrigin = origin) {
  return fetch(origin, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', Origin: requestOrigin },
    body,
  })
}

test('executes the submitted SQL unchanged and returns ordered text cells', async () => {
  const sql = 'select 9007199254740993 as n, null as n;\n'
  const response = await post(JSON.stringify({ sql }))
  expect(response.status).toBe(200)
  expect(await response.json()).toEqual({ results })
  expect(execute).toHaveBeenCalledExactlyOnceWith(sql)
})

test.each([
  ['another origin', () => post('{"sql":"delete from events"}', 'http://127.0.0.1:1234'), 403],
  ['a missing origin', () => fetch(origin, { method: 'POST' }), 403],
  ['a GET', () => fetch(origin), 405],
  ['malformed JSON', () => post('{'), 400],
  ['blank SQL', () => post('{"sql":"  "}'), 400],
  ['oversized input', () => post(JSON.stringify({ sql: 'x'.repeat(65_537) })), 413],
] as const)('rejects %s before executing SQL', async (_label, request, status) => {
  expect((await request()).status).toBe(status)
  expect(execute).not.toHaveBeenCalled()
})
