//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

import type { MembershipResponse } from './gen/basisdb/admin/v1/admin_pb'

export function quorumLabel({
  voters,
  joint,
}: Pick<MembershipResponse, 'voters' | 'joint'>): string {
  // Membership returns the union of voters. In joint consensus each configuration needs a majority.
  if (joint) return 'Majority of each configuration'
  if (!voters.length) return 'No voters configured'
  if (voters.length === 1) return '1 voter'
  return `${Math.floor(voters.length / 2) + 1} of ${voters.length} voters`
}
