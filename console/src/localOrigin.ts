//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

import type { IncomingMessage } from 'node:http'

export function fromLocalOrigin({ headers: { host, origin }, socket }: IncomingMessage) {
  const port = socket.localPort
  return (
    socket.localAddress === '127.0.0.1' &&
    (host === `127.0.0.1:${port}` || host === `localhost:${port}`) &&
    origin === `http://${host}`
  )
}
