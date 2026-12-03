//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

import { useQuery } from '@tanstack/react-query'
import {
  Background,
  BackgroundVariant,
  Controls,
  ReactFlow,
  type Edge,
  type Node,
} from '@xyflow/react'
import { Layers2, Server } from 'lucide-react'
import { readMembership } from './api'
import type { RangeStatus } from './gen/basisdb/kv/v1/kv_pb'
import { quorumLabel } from './membership'
import { ErrorState, LoadingRows } from './ui'
import '@xyflow/react/dist/style.css'

export default function RangeTopology({
  range,
  localMember,
}: {
  range: RangeStatus
  localMember: bigint
}) {
  const membership = useQuery({
    queryKey: ['membership', range.rangeId.toString()],
    queryFn: ({ signal }) => readMembership({ rangeId: range.rangeId }, { signal }),
    refetchInterval: 5000,
  })

  if (membership.isError) {
    return (
      <div className="cluster-panel">
        <ErrorState error={membership.error} retry={() => void membership.refetch()} />
        <p className="cluster-note">
          For a token-mode node, set BASISDB_ADMIN_TOKEN on the console server.
        </p>
      </div>
    )
  }
  if (!membership.data) return <LoadingRows />
  const { voters, learners } = membership.data
  const members = [
    ...voters.map((id) => ({ id, role: 'Voter' })),
    ...learners.map((id) => ({ id, role: 'Learner' })),
  ]
  const root = 'range'
  const pitch = 184
  const across = Math.max(1, Math.min(5, members.length))
  const nodes: Node[] = [
    {
      id: root,
      type: 'input',
      position: { x: ((across - 1) * pitch) / 2, y: 0 },
      className: 'range-map-root',
      selectable: false,
      data: {
        label: (
          <div className="range-map-label">
            <Layers2 size={17} />
            <strong>Range {range.rangeId.toString()}</strong>
            <span>Raft group</span>
          </div>
        ),
      },
    },
    ...members.map(
      ({ id, role }, index): Node => ({
        id: id.toString(),
        type: 'output',
        position: { x: (index % across) * pitch, y: 166 + Math.floor(index / across) * 108 },
        className: id === localMember ? 'range-map-local' : '',
        selectable: false,
        data: {
          label: (
            <div className="range-map-label" title={`Member ${id}`}>
              <Server size={17} />
              <strong>Node {(id >> 32n).toString()}</strong>
              <span>
                {role}
                {id === localMember ? ' · This node' : ''}
              </span>
            </div>
          ),
        },
      }),
    ),
  ]
  const edges: Edge[] = members.map(({ id }) => ({
    id: `member-${id}`,
    source: root,
    target: id.toString(),
    type: 'default',
    selectable: false,
    focusable: false,
    style: {
      stroke: 'var(--basis-blue-light)',
      strokeWidth: 1.6,
      strokeDasharray: '2 5',
      strokeLinecap: 'round',
    },
  }))

  return (
    <section className="cluster-panel" aria-label="Range topology">
      <div className="cluster-panel-header">
        <div>
          <span>Quorum required</span>
          <strong>{quorumLabel(membership.data)}</strong>
        </div>
        <div>
          <span>Local Raft status</span>
          <strong>{range.mode}</strong>
        </div>
        <div>
          <span>Learners</span>
          <strong>{learners.length}</strong>
        </div>
      </div>
      <div className="range-map">
        <ReactFlow
          key={range.rangeId.toString()}
          nodes={nodes}
          edges={edges}
          fitView
          fitViewOptions={{ maxZoom: 1, padding: 0.24 }}
          minZoom={0.15}
          maxZoom={1.8}
          className="dark"
          nodesDraggable={false}
          nodesConnectable={false}
          elementsSelectable={false}
          zoomOnScroll={false}
          preventScrolling={false}
        >
          <Background variant={BackgroundVariant.Dots} gap={20} size={1} color="var(--line)" />
          <Controls showInteractive={false} />
        </ReactFlow>
      </div>
      <p className="cluster-note">
        Links show membership. Quorum health requires live peer connectivity data.
      </p>
    </section>
  )
}
