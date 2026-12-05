//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

import { useState } from 'react'
import type { ReadRequest } from './handoff'

export function ReadRequestView({ request }: { request: ReadRequest }) {
  const [feedback, setFeedback] = useState('')
  if (import.meta.env.DEV && import.meta.env.MODE === 'preview') return null

  async function copy(text: string) {
    try {
      await navigator.clipboard.writeText(text)
      setFeedback('Copied')
    } catch {
      setFeedback('Clipboard unavailable')
    }
  }

  return (
    <details className="api-request" onToggle={() => setFeedback('')}>
      <summary>API request</summary>
      <p>{request.purpose}</p>
      <pre>{request.command}</pre>
      <div>
        <button className="button" type="button" onClick={() => void copy(request.command)}>
          Copy as cURL
        </button>
        <button
          className="button"
          type="button"
          onClick={() => void copy([request.purpose, request.command, request.check].join('\n\n'))}
        >
          Copy for agent
        </button>
        <span role="status">{feedback}</span>
      </div>
    </details>
  )
}
