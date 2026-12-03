# BasisDB Documentation

## Use BasisDB

- [Quickstart](quickstart.md): one node, then three, on this machine.
- [Explore a database](guides/console.md) with the CLI or local console.
- [Run in a container](guides/container.md): the image, a config and one node.
- [API reference](api.md): every KV, transaction, range, watch and admin call,
  with its errors.
- [Go client](guides/go-client.md): generated Connect types and a runnable
  example.
- [Build an event log](guides/event-log.md): appends as transactions, reads
  as ranges and follows as watches.

The normative specifications live in [`/spec/`](../spec/).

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
