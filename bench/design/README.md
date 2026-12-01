# Design experiments

Each directory answers one design question with a standalone program and
records what it measured. None is part of the workspace or the product.

| Directory | Question | Verdict |
|---|---|---|
| `floors` | How fast can the machine read, sort, hash and dispatch at all? | The bound each adopted approach is held to |
| `seek` | Does a tile index beat binary search for seeking a dense sequence? | One ordered range read beats both |
| `swizzle` | Can an XOR swizzle replace a hash prefix for time-ordered keys? | Yes, at 11x lower cost |
| `egraph` | Is an e-graph fast enough to choose plans per query? | Yes, with the iteration limit set from plan depth |
| `codecs` | Does bit-packing beat zstd for integer columns? | Yes, 25x to 66x faster decode |
| `selfsort` | Does sorting each segment by its low-cardinality columns pay? | Yes, grouped counts read runs instead of rows |
| `seal` | How cheap can that sort be? | A counting sort cuts the seal premium from 17.9 ms to 4.7 ms |
| `compressed` | Can filters run on bit-packed codes without decoding? | Yes, 1.4x to 2.4x faster with AVX-512 |
| `roaring` | Where do roaring bitmaps beat hash sets, dense bitmaps and scans? | Deletion vectors, posting lists below 5% selectivity, parallel distinct counts |

Every number comes from one idle 8-core Zen 5 VM (AMD EPYC 9B45, AVX-512),
pinned to one core unless its table says otherwise. `roaring` ran on a shared
Threadripper 9980X. Run any experiment from its
directory:

```sh
RUSTFLAGS='-C target-cpu=native' cargo run --release
```
