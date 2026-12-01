# Design experiments

Each directory answers one design question with a standalone program and
records what it measured. None is part of the workspace or the product.

| Directory | Question | Verdict |
|---|---|---|
| `seek` | Does a tile index beat binary search for seeking a dense sequence? | One ordered range read beats both |
| `swizzle` | Can an XOR swizzle replace a hash prefix for time-ordered keys? | Yes, at 11x lower cost |
| `egraph` | Is an e-graph fast enough to choose plans per query? | Yes, with the iteration limit set from plan depth |
| `codecs` | Does bit-packing beat zstd for integer columns? | Yes, 24x to 81x faster decode |
| `selfsort` | Does sorting each segment by its low-cardinality columns pay? | Yes, grouped counts read runs instead of rows |
| `seal` | How cheap can that sort be? | A counting sort cuts the seal premium from 17 ms to 4 ms |
| `compressed` | Can filters run on bit-packed codes without decoding? | Yes, 1.4x to 2.1x faster with AVX-512 |

Run any experiment from its directory:

```sh
cargo run --release
```

`codecs`, `selfsort`, `seal` and `compressed` were measured with `RUSTFLAGS='-C target-cpu=native'`.
