//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

import { tableRead } from './handoff'
import { nodeOrigin } from './api'
import { ReadRequestView } from './ReadRequestView'
import { useState } from 'react'
import type { UseQueryResult } from '@tanstack/react-query'
import { Braces, Search, Table2 } from 'lucide-react'
import { CatalogNotPublished, type SqlTable } from './catalog'
import { ErrorState } from './ui'

export function TableCatalog({
  catalog,
  selected,
  hasDraft,
  disabled,
  onSelect,
  onDraft,
}: {
  catalog: UseQueryResult<SqlTable[]>
  selected?: SqlTable
  hasDraft: boolean
  disabled: boolean
  onSelect: (table: SqlTable) => void
  onDraft: (name: string) => void
}) {
  const [filter, setFilter] = useState('')
  const tables = catalog.data?.filter((table) =>
    table.name.toLowerCase().includes(filter.toLowerCase()),
  )

  if (catalog.isError) {
    return (
      <aside className="query-catalog" aria-label="Table catalog">
        <h2>Tables</h2>
        {catalog.error instanceof CatalogNotPublished ? (
          <form
            className="table-by-name"
            onSubmit={(event) => {
              event.preventDefault()
              if (filter.trim() && !disabled) onDraft(filter)
            }}
          >
            <p>{catalog.error.message} Enter a known table name to draft a query.</p>
            <label className="sidebar-search">
              <Table2 size={14} />
              <input
                aria-label="Table name"
                placeholder="Table name"
                value={filter}
                onChange={(event) => setFilter(event.target.value)}
              />
            </label>
            <button type="submit" className="button" disabled={disabled || !filter.trim()}>
              {hasDraft ? 'Replace draft with SELECT' : 'Draft SELECT'}
            </button>
          </form>
        ) : (
          <ErrorState error={catalog.error} retry={() => void catalog.refetch()} />
        )}
      </aside>
    )
  }

  return (
    <aside className="query-catalog" aria-label="Table catalog">
      <h2>Tables</h2>
      <label className="sidebar-search">
        <Search size={14} />
        <input
          aria-label="Find table"
          value={filter}
          placeholder="Find table…"
          onChange={(event) => setFilter(event.target.value)}
        />
      </label>
      {catalog.isPending && <p role="status">Loading tables…</p>}
      {tables?.length === 0 && <p>{filter ? 'No matching tables' : 'No tables yet'}</p>}
      {tables && tables.length > 0 && (
        <ul className="catalog-tables">
          {tables.map((table) => (
            <li key={table.name}>
              <button
                type="button"
                aria-pressed={selected?.name === table.name}
                onClick={() => onSelect(table)}
              >
                {table.kind === 'documents' ? <Braces size={14} /> : <Table2 size={14} />}
                <span>{table.name}</span>
              </button>
            </li>
          ))}
        </ul>
      )}
      {selected && (
        <section className="catalog-columns" aria-label="Selected table">
          <h3>{selected.name}</h3>
          <dl>
            {selected.columns.map((column) => (
              <div key={column.name}>
                <dt>{column.name}</dt>
                <dd>{column.data_type}</dd>
              </div>
            ))}
          </dl>
          {selected.kind === 'documents' && (
            <p>Preview rows to see the fields inside each document.</p>
          )}
          <button
            type="button"
            className="button"
            disabled={disabled}
            onClick={() => onDraft(selected.name)}
          >
            {hasDraft ? 'Replace draft with SELECT' : 'Draft SELECT'}
          </button>
          <ReadRequestView key={selected.name} request={tableRead(nodeOrigin, selected.name)} />
        </section>
      )}
    </aside>
  )
}
