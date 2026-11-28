# BasisDB Documentation

This directory holds the style guides and the historical design notes. The
normative specifications live in [`/spec/`](../spec/).

## Specifications

Start with [`/spec/README.md`](../spec/README.md). It covers the product
contract, database IR, MVCC, bounded time, transactions, placement, consensus,
catalogs, and delivery order.

## Style

- [`style/shell.md`](style/shell.md): how BasisDB shell scripts are laid out,
  take input, name their values, clean up after themselves and get checked.

## Design Notes

The original consolidated notes remain in
[`design-notes.md`](design-notes.md). They preserve design history and contain
superseded decisions. Do not use them as the implementation contract.
