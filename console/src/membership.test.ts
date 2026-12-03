//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

import { expect, test } from 'vitest'
import { quorumLabel } from './membership'

test('a stable configuration needs a strict majority of its voters', () => {
  expect(quorumLabel({ voters: [1n], joint: false })).toBe('1 voter')
  expect(quorumLabel({ voters: [1n, 2n, 3n], joint: false })).toBe('2 of 3 voters')
  expect(quorumLabel({ voters: [1n, 2n, 3n, 4n], joint: false })).toBe('3 of 4 voters')
})

test('a joint configuration cannot be reduced to a majority of the voter union', () => {
  expect(quorumLabel({ voters: [1n, 2n, 3n, 4n], joint: true })).toBe(
    'Majority of each configuration',
  )
})

test('an unconfigured range has no electorate', () => {
  expect(quorumLabel({ voters: [], joint: false })).toBe('No voters configured')
})
