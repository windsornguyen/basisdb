# BasisDB Agent Rules

## Style and Commits

- Follow [docs/style/rust.md](docs/style/rust.md) for Rust code and
  [docs/style/shell.md](docs/style/shell.md) for shell scripts.
- Validate commit messages against `commitlint.config.js` using
  `.agents/skills/commit/scripts/check.sh`.
- Regenerate GitHub Actions workflows from `ci/*.ts` with `npm run ci:generate`
  and verify with `npm run check:workflows`. Never edit `.github/workflows/`
  directly.

## Protocol Models

- A change to a distributed protocol in `spec/` ships together with a change
  to its TLA+ model and a passing TLC run (`ci/check-models.sh`).
- Protocol models live in a `tla/` directory beside the crate that implements
  the protocol (for example `basisdb-node/tla/` and `basisdb-mvcc/tla/`).
- Whole-design models that compose multiple protocols live in `spec/tla/`.
- If TLC finds an invariant violation, do not weaken the invariant: record the
  counterexample trace and the contradicted spec text in `tla/FINDINGS.md`
  beside the model, and change the model only when the model itself disagrees
  with the spec.
