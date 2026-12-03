//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

import { statusRead } from './handoff'
import { ReadRequestView } from './ReadRequestView'
import { lazy, Suspense, useState } from 'react'
import { nodeOrigin, formatBytes } from './api'
import type { StatusResponse } from './gen/basisdb/kv/v1/kv_pb'
import { ErrorState, LoadingRows, TableCell } from './ui'
import './cluster.css'

const RangeTopology = lazy(() => import('./RangeTopology'))

const sections = ['Topology', 'Ranges', 'Storage'] as const

function boundary(key: Uint8Array, unbounded: string) {
  if (!key.length) return unbounded
  return '0x' + Array.from(key, (byte) => byte.toString(16).padStart(2, '0')).join('')
}

export function NodeView({
  status,
  error,
  loading,
}: {
  status?: StatusResponse
  error: unknown
  loading: boolean
}) {
  const [section, setSection] = useState<(typeof sections)[number]>('Topology')
  const [rangeId, setRangeId] = useState('')
  if (loading) return <LoadingRows />
  if (error) return <ErrorState error={error} />
  if (!status) return null
  const range =
    status.ranges.find((item) => item.rangeId.toString() === rangeId) ?? status.ranges[0]

  return (
    <section className="node-surface" aria-label="Cluster">
      <div className="cluster-navigation">
        <nav aria-label="Cluster views">
          {sections.map((item) => (
            <button
              key={item}
              type="button"
              aria-pressed={section === item}
              onClick={() => setSection(item)}
            >
              {item}
            </button>
          ))}
        </nav>
        {section === 'Topology' && range && (
          <label>
            Range
            <select
              value={range.rangeId.toString()}
              onChange={(event) => setRangeId(event.target.value)}
            >
              {status.ranges.map((item) => (
                <option key={item.rangeId.toString()} value={item.rangeId.toString()}>
                  {item.rangeId.toString()}
                </option>
              ))}
            </select>
          </label>
        )}
      </div>

      {section === 'Topology' &&
        (range ? (
          <Suspense fallback={<LoadingRows />}>
            <RangeTopology range={range} localMember={status.nodeId} />
          </Suspense>
        ) : (
          <p>No ranges reported.</p>
        ))}
      {section === 'Ranges' && (
        <div className="cluster-table">
          <table className="data-table reflow-table" role="table">
            <thead role="rowgroup">
              <tr role="row">
                <th role="columnheader" scope="col">
                  Range
                </th>
                <th role="columnheader" scope="col">
                  Key interval
                </th>
                <th role="columnheader" scope="col">
                  Local status
                </th>
                <th role="columnheader" scope="col">
                  Keys
                </th>
                <th role="columnheader" scope="col">
                  Applied index
                </th>
              </tr>
            </thead>
            <tbody role="rowgroup">
              {status.ranges.map((item) => (
                <tr role="row" key={item.rangeId.toString()}>
                  <TableCell label="Range">
                    <button
                      className="text-button"
                      onClick={() => {
                        setRangeId(item.rangeId.toString())
                        setSection('Topology')
                      }}
                    >
                      {item.rangeId.toString()}
                    </button>
                  </TableCell>
                  <TableCell
                    label="Key interval"
                    className="mono"
                    title={`${boundary(item.startKey, 'Start')} to ${boundary(item.endKey, 'End')}`}
                  >
                    {boundary(item.startKey, 'Start')} to {boundary(item.endKey, 'End')}
                  </TableCell>
                  <TableCell label="Local status">{item.mode}</TableCell>
                  <TableCell label="Keys" className="mono">
                    {item.keyCount.toLocaleString()}
                  </TableCell>
                  <TableCell label="Applied index" className="mono">
                    {item.appliedIndex.toLocaleString()}
                  </TableCell>
                </tr>
              ))}
            </tbody>
          </table>
          {!status.ranges.length && <p className="cluster-note">No ranges reported.</p>}
        </div>
      )}
      {section === 'Storage' && (
        <section className="cluster-panel" aria-label="Local storage">
          <div className="cluster-panel-header">
            <div>
              <span>Local member ID</span>
              <strong className="mono">{status.nodeId.toString()}</strong>
            </div>
            <div>
              <span>First range storage limit</span>
              <strong>{formatBytes(status.limitBytes)}</strong>
            </div>
          </div>
          <div className="cluster-table">
            <table className="data-table reflow-table" role="table">
              <thead role="rowgroup">
                <tr role="row">
                  <th role="columnheader" scope="col">
                    Range
                  </th>
                  <th role="columnheader" scope="col">
                    Stored bytes
                  </th>
                  <th role="columnheader" scope="col">
                    Compacted through
                  </th>
                  <th role="columnheader" scope="col">
                    Snapshots
                  </th>
                </tr>
              </thead>
              <tbody role="rowgroup">
                {status.ranges.map((item) => (
                  <tr role="row" key={item.rangeId.toString()}>
                    <TableCell label="Range" className="mono">
                      {item.rangeId.toString()}
                    </TableCell>
                    <TableCell label="Stored bytes" className="mono">
                      {formatBytes(item.storeBytes)}
                    </TableCell>
                    <TableCell label="Compacted through" className="mono">
                      {item.compactionWatermark.toLocaleString()}
                    </TableCell>
                    <TableCell label="Snapshots" className="mono">
                      {item.snapshotsInstalled.toLocaleString()}
                    </TableCell>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        </section>
      )}
      <ReadRequestView request={statusRead(nodeOrigin)} />
    </section>
  )
}
