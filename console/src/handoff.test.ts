//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

import { execFileSync } from 'node:child_process'
import { expect, test } from 'vitest'
import { recordRead, sqlCommand, statusRead, tableRead } from './handoff'

const origin = 'http://127.0.0.1:19090'

// Capture the command's arguments after POSIX shell parsing.
function argv(program: 'curl' | 'psql', command: string) {
  const script = `${program}() { printf '%s\\0' "$@"; }\n${command}`
  return execFileSync('/bin/sh', ['-c', script], {
    encoding: 'utf8',
    env: { BASISDB_TOKEN: 'test-read-token' },
  })
    .split('\0')
    .slice(0, -1)
}

test('row reads encode the table as a single URL segment', () => {
  const { command } = tableRead(origin, "order/Alice's book")
  expect(argv('curl', command)).toContain(
    origin + "/v1/tables/order%2FAlice's%20book/rows?limit=20",
  )
  expect(command).not.toContain('test-read-token')
})

test('KV handoffs preserve exact JSON names and keys', () => {
  const body = { namespace: "team's", key: 'has \n "quotes" and $HOME' }
  const { command } = recordRead(origin, body.namespace, body.key)
  expect(argv('curl', command)).toContain(JSON.stringify(body))
  expect(argv('curl', command)).toContain('Authorization: Bearer test-read-token')
})

test('cluster inspection uses the node status read', () => {
  expect(argv('curl', statusRead(origin).command)).toContain(
    origin + '/basisdb.kv.v1.KvService/Status',
  )
})

test('psql receives a multiline draft as one exact argument', () => {
  const draft = "SELECT * FROM books\nWHERE title = 'Alice''s book';"
  const command = sqlCommand(5433, draft)
  expect(command).toBeDefined()
  expect(argv('psql', command!)).toEqual([
    '-X',
    '-w',
    '-v',
    'ON_ERROR_STOP=1',
    '-h',
    '127.0.0.1',
    '-p',
    '5433',
    '-U',
    'basisdb',
    '-d',
    'basisdb',
    '-c',
    draft,
  ])
})

test.each(['', '\\dt', ' \\help', 'abc\0def'])(
  'copies no replay command for non-SQL input',
  (sql) => {
    expect(sqlCommand(5433, sql)).toBeUndefined()
  },
)
