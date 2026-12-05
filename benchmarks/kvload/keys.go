//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

package main

import (
	"math"
	"math/rand/v2"
	"sort"
)

// zipf draws key indexes 0..n with P(i) proportional to 1/(i+1)^theta,
// YCSB's Zipfian shape, by inverting the exact CDF. The keyspace is small,
// so the table is exact where YCSB's generator approximates. One key is the
// single-hot-key case. The Rust harness draws keys the same way.
type zipf struct {
	cdf []float64
}

func newZipf(n int, theta float64) *zipf {
	weights := make([]float64, n)
	total := 0.0
	for i := range weights {
		weights[i] = 1 / math.Pow(float64(i+1), theta)
		total += weights[i]
	}
	cdf := make([]float64, n)
	sum := 0.0
	for i, w := range weights {
		sum += w / total
		cdf[i] = sum
	}
	return &zipf{cdf: cdf}
}

func (z *zipf) draw(rng *rand.Rand) int {
	u := rng.Float64()
	return min(sort.SearchFloat64s(z.cdf, u), len(z.cdf)-1)
}
