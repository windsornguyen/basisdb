//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

import { lazy, Suspense, useState } from 'react'
import { formatBytes } from './api'
import type { StatusResponse } from './gen/basisdb/kv/v1/kv_pb'
import { ErrorState, LoadingRows } from './ui'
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
          <table className="data-table">
            <thead>
              <tr>
                <th>Range</th>
                <th>Key interval</th>
                <th>Local Raft status</th>
                <th>Keys</th>
                <th>Applied index</th>
              </tr>
            </thead>
            <tbody>
              {status.ranges.map((item) => (
                <tr key={item.rangeId.toString()}>
                  <td>
                    <button
                      className="text-button"
                      onClick={() => {
                        setRangeId(item.rangeId.toString())
                        setSection('Topology')
                      }}
                    >
                      {item.rangeId.toString()}
                    </button>
                  </td>
                  <td
                    className="mono"
                    title={`${boundary(item.startKey, 'Start')} to ${boundary(item.endKey, 'End')}`}
                  >
                    {boundary(item.startKey, 'Start')} to {boundary(item.endKey, 'End')}
                  </td>
                  <td>{item.mode}</td>
                  <td className="mono">{item.keyCount.toLocaleString()}</td>
                  <td className="mono">{item.appliedIndex.toLocaleString()}</td>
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
            <table className="data-table">
              <thead>
                <tr>
                  <th>Range</th>
                  <th>Stored bytes</th>
                  <th>Compaction watermark</th>
                  <th>Snapshots installed</th>
                </tr>
              </thead>
              <tbody>
                {status.ranges.map((item) => (
                  <tr key={item.rangeId.toString()}>
                    <td className="mono">{item.rangeId.toString()}</td>
                    <td className="mono">{formatBytes(item.storeBytes)}</td>
                    <td className="mono">{item.compactionWatermark.toLocaleString()}</td>
                    <td className="mono">{item.snapshotsInstalled.toLocaleString()}</td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        </section>
      )}
    </section>
  )
}
