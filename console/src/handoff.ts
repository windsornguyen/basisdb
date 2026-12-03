//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

export type ReadRequest = {
  purpose: string
  command: string
  check: string
}

function shellArg(text: string) {
  return "'" + text.replaceAll("'", "'\\''") + "'"
}

function curlRead(url: string, body?: Record<string, string>) {
  const args = [
    'curl -sS --fail-with-body',
    '-H "Authorization: Bearer ${BASISDB_TOKEN:-}"',
  ]
  if (body)
    args.push("-H 'Content-Type: application/json'", '--data ' + shellArg(JSON.stringify(body)))
  args.push('--url ' + shellArg(url))
  return args.join(' \\\n  ')
}

export function tableRead(origin: string, name: string): ReadRequest {
  return {
    purpose: `Read up to 20 rows from table ${JSON.stringify(name)}.`,
    command: curlRead(`${origin}/v1/tables/${encodeURIComponent(name)}/rows?limit=20`),
    check: 'Expect ordered columns and at most 20 rows. Each cell is text or null.',
  }
}

export function recordRead(origin: string, namespace: string, key: string): ReadRequest {
  return {
    purpose: `Read key ${JSON.stringify(key)} in namespace ${JSON.stringify(namespace)}.`,
    command: curlRead(`${origin}/basisdb.kv.v1.KvService/Get`, { namespace, key }),
    check: 'Verify the returned namespace and key. The body uses Base64.',
  }
}

export function statusRead(origin: string): ReadRequest {
  return {
    purpose: 'Inspect the connected node and its ranges.',
    command: curlRead(`${origin}/basisdb.kv.v1.KvService/Status`, {}),
    check: 'Read the node ID and the local Raft status for each range.',
  }
}

export function sqlCommand(port: number, sql: string): string | undefined {
  // psql interprets a leading backslash as a client command. The SQL editor sends SQL only.
  if (!sql.trim() || sql.trimStart().startsWith('\\') || sql.includes('\0')) return undefined
  return `PGPASSWORD="\${BASISDB_TOKEN:-}" PGHOSTADDR=127.0.0.1 PGPASSFILE=/dev/null PGSSLMODE=disable psql -X -w -v ON_ERROR_STOP=1 -h 127.0.0.1 -p ${port} -U basisdb -d basisdb -c ${shellArg(sql)}`
}
