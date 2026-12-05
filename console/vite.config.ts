//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

import { fileURLToPath } from 'node:url'
import react from '@vitejs/plugin-react'
import { defineConfig, loadEnv, type PluginOption } from 'vite'
import { fromLocalOrigin } from './src/localOrigin.ts'
import { sqlPath } from './src/sql.ts'
import { connectSql, sqlEndpoint } from './src/sqlServer.ts'

export default defineConfig(({ command, mode }) => {
  const env = loadEnv(mode, process.cwd(), 'BASISDB_')
  const backend = new URL(env.BASISDB_API_URL ?? 'http://127.0.0.1:19090')
  // The client token for a node in token mode; the proxy adds it to every call.
  const headers: Record<string, string> = env.BASISDB_TOKEN
    ? { Authorization: `Bearer ${env.BASISDB_TOKEN}` }
    : {}
  if (!['http:', 'https:'].includes(backend.protocol)) {
    throw new Error('BASISDB_API_URL must use HTTP or HTTPS')
  }
  const plugins: PluginOption[] = [react()]
  const sqlPort = command === 'serve' && mode !== 'preview' ? env.BASISDB_SQL_PORT : undefined
  if (sqlPort !== undefined) {
    const port = Number(sqlPort)
    if (!/^\d+$/.test(sqlPort) || port < 1 || port > 65_535) {
      throw new Error('BASISDB_SQL_PORT must be a TCP port from 1 to 65535')
    }
    plugins.push({
      name: 'basisdb-sql',
      configureServer(server) {
        server.middlewares.use(sqlPath, sqlEndpoint(connectSql(port, env.BASISDB_TOKEN ?? '')))
      },
    })
  }
  return {
    base: './',
    plugins,
    define: {
      'import.meta.env.BASISDB_SQL_ENABLED': JSON.stringify(sqlPort !== undefined),
      'import.meta.env.BASISDB_SQL_PORT': JSON.stringify(
        sqlPort === undefined ? null : Number(sqlPort),
      ),
      'import.meta.env.BASISDB_API_ORIGIN': JSON.stringify(backend.origin),
    },
    server: {
      port: 4173,
      strictPort: true,
      fs: {
        allow: [
          fileURLToPath(new URL('./', import.meta.url)),
          fileURLToPath(new URL('../docs/assets/', import.meta.url)),
        ],
      },
      proxy: {
        '/basisdb.kv.v1.KvService/': { target: backend.origin, changeOrigin: true, headers },
        ...(mode !== 'preview' && {
          '^/v1/tables$': { target: backend.origin, changeOrigin: true, headers },
          '^/basisdb\\.admin\\.v1\\.AdminService/Membership$': {
            target: backend.origin,
            changeOrigin: true,
            headers: env.BASISDB_ADMIN_TOKEN
              ? { Authorization: `Bearer ${env.BASISDB_ADMIN_TOKEN}` }
              : {},
            bypass: (request) =>
              request.method === 'POST' && fromLocalOrigin(request) ? undefined : false,
          },
        }),
      },
    },
  }
})
