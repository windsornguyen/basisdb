//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

import { useRef, useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { Check, Clipboard, Database, Play } from 'lucide-react'
import { sqlCommand } from './handoff'
import { listTables } from './catalog'
import { TableCatalog } from './TableCatalog'
import { sqlPath, type SqlReply, type SqlResult } from './sql'
import { ErrorState, TableCell } from './ui'
import './query.css'

const sqlDocs =
  'https://github.com/dedalus-labs/basisdb/blob/main/docs/quickstart.md#json-in-sql-out'

async function runSql(sql: string) {
  const response = await fetch(sqlPath, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ sql }),
  })
  const reply = (await response.json()) as SqlReply
  if ('error' in reply) {
    const message =
      response.status === 422
        ? `${reply.error} If you ran a batch, earlier statements may have committed.`
        : reply.error
    throw new Error(message)
  }
  return reply.results
}

export function QueryView({ active }: { active: boolean }) {
  const [sql, setSql] = useState('')
  const [copy, setCopy] = useState<'idle' | 'copied' | 'failed'>('idle')
  const editor = useRef<HTMLTextAreaElement>(null)
  const [tableName, setTableName] = useState('')
  const catalog = useQuery({
    queryKey: ['tables'],
    queryFn: ({ signal }) => listTables(signal),
    enabled: active,
  })
  const selected = catalog.isSuccess
    ? catalog.data.find((table) => table.name === tableName)
    : undefined
  const client = useQueryClient()
  const run = useMutation({
    mutationFn: runSql,
    onSettled: () => {
      // A batch can commit writes before a later statement fails.
      void client.invalidateQueries()
    },
  })
  const singleResult = run.data?.length === 1 ? run.data[0] : undefined
  const enabled = import.meta.env.BASISDB_SQL_ENABLED
  const preview = import.meta.env.DEV && import.meta.env.MODE === 'preview'
  const canRun = enabled && !run.isPending && Boolean(sql.trim())
  const shortcut = /Mac|iPhone|iPad/.test(navigator.platform) ? '⌘' : 'Ctrl'

  async function copyForAgent() {
    const prompt = [
      "Draft a query for BasisDB's PostgreSQL dialect for me to review and run.",
      'Ask me which table or document fields to use if that information is missing.',
      `[BasisDB SQL guide](${sqlDocs})`,
      ...(selected
        ? [
            '',
            `Selected table ${JSON.stringify(selected.name)}`,
            ...selected.columns.map(
              ({ name, data_type }) => `- ${JSON.stringify(name)} (${data_type})`,
            ),
          ]
        : []),
    ].join('\n')
    const command = enabled ? sqlCommand(import.meta.env.BASISDB_SQL_PORT, sql) : undefined
    const sections = [prompt]
    if (sql.trim()) sections.push(`Current draft\n${sql}`)
    if (command) sections.push(`Run on the console host after review\n${command}`)
    try {
      await navigator.clipboard.writeText(sections.join('\n\n'))
      setCopy('copied')
    } catch {
      setCopy('failed')
    }
  }

  if (!active) return null

  return (
    <div className="query-view">
      <TableCatalog
        catalog={catalog}
        selected={selected}
        hasDraft={Boolean(sql.trim())}
        disabled={run.isPending}
        onSelect={(table) => {
          setTableName(table.name)
          setCopy('idle')
        }}
        onDraft={(name) => {
          const identifier = '"' + name.replaceAll('"', '""') + '"'
          setSql(`SELECT *
FROM ${identifier}
LIMIT 20;`)
          editor.current?.focus()
          setCopy('idle')
        }}
      />
      <div className="query-workbench">
        <form
          className="query-editor"
          onSubmit={(event) => {
            event.preventDefault()
            if (canRun) run.mutate(sql)
          }}
        >
          <div className="query-toolbar">
            <label htmlFor="sql-draft">SQL</label>
            <span className="query-dialect">PostgreSQL dialect</span>
            <button type="button" className="button query-copy" onClick={() => void copyForAgent()}>
              {copy === 'copied' ? <Check size={14} /> : <Clipboard size={14} />}
              {copy === 'copied' ? 'Copied for agent' : 'Copy for agent'}
            </button>
            <button
              className="button primary"
              type="submit"
              disabled={!canRun}
              aria-keyshortcuts="Control+Enter Meta+Enter"
            >
              <Play size={14} />
              Run
              <kbd aria-hidden="true">{shortcut} Enter</kbd>
            </button>
          </div>
          {copy === 'failed' && <ErrorState error={new Error('Clipboard unavailable')} />}
          <div className="query-input">
            <textarea
              id="sql-draft"
              rows={4}
              ref={editor}
              className="mono"
              placeholder="Write a query or draft a SELECT from Tables."
              value={sql}
              readOnly={run.isPending}
              spellCheck={false}
              autoCapitalize="off"
              autoComplete="off"
              onChange={(event) => {
                setSql(event.target.value)
                setCopy('idle')
              }}
              onKeyDown={(event) => {
                if (event.key === 'Enter' && (event.metaKey || event.ctrlKey)) {
                  event.preventDefault()
                  event.currentTarget.form?.requestSubmit()
                }
              }}
            />
          </div>
        </form>

        <section
          className="query-results"
          aria-labelledby="query-results-title"
          aria-busy={run.isPending}
        >
          <div className="query-results-heading">
            <h2 id="query-results-title">Results</h2>
            {singleResult && <ResultSummary result={singleResult} />}
            {(run.isError || run.isSuccess) && run.variables !== sql && (
              <span className="previous-run">Previous run</span>
            )}
          </div>
          {!enabled ? (
            <div className="query-empty">
              <Database size={20} strokeWidth={1.5} />
              <p>
                {preview
                  ? 'Connect a live node to run SQL.'
                  : 'The console needs a local SQL listener.'}
              </p>
              <a href={sqlDocs} target="_blank" rel="noreferrer">
                SQL setup guide
              </a>
              {import.meta.env.DEV && <code>BASISDB_SQL_PORT=5433 npm run dev</code>}
            </div>
          ) : run.isPending ? (
            <div className="query-empty" role="status">
              Running query…
            </div>
          ) : run.isError ? (
            <ErrorState error={run.error} />
          ) : run.data ? (
            run.data.map((result, index) => (
              <Result key={index} result={result} showSummary={!singleResult} />
            ))
          ) : (
            <div className="query-empty">
              <Database size={20} strokeWidth={1.5} />
              <p>Run a query to see results here.</p>
            </div>
          )}
        </section>
      </div>
    </div>
  )
}

function ResultSummary({ result }: { result: SqlResult }) {
  const { columns, command, rows, rowCount } = result
  return (
    <span className="result-summary" role="status">
      {command || 'No statement'}
      {rowCount !== null && ` · ${rowCount.toLocaleString()} ${rowCount === 1 ? 'row' : 'rows'}`}
      {columns.length > 0 &&
        rowCount !== null &&
        rowCount > rows.length &&
        ` · Showing first ${rows.length}`}
    </span>
  )
}

function Result({ result, showSummary }: { result: SqlResult; showSummary: boolean }) {
  const { columns, rows } = result
  return (
    <div className="query-result">
      {showSummary && <ResultSummary result={result} />}
      {columns.length > 0 && (
        <div
          className="query-result-scroll"
          tabIndex={0}
          role="region"
          aria-label="SQL result rows"
        >
          <table
            className={
              columns.length > 2 ? 'query-result-table reflow-table' : 'query-result-table'
            }
            role="table"
            data-wide={columns.length > 8}
          >
            <thead role="rowgroup">
              <tr role="row">
                {columns.map((column, index) => (
                  <th role="columnheader" key={index} scope="col">
                    {column}
                  </th>
                ))}
              </tr>
            </thead>
            <tbody role="rowgroup">
              {rows.map((row, index) => (
                <tr role="row" key={index}>
                  {row.map((value, cell) => (
                    <TableCell key={cell} label={columns[cell]}>
                      {value === null ? <i>NULL</i> : value}
                    </TableCell>
                  ))}
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}
    </div>
  )
}
