---
name: shell
description: Write, review or change a BasisDB shell script by following docs/style/shell.md. Use before you add or edit any .sh file, or a shell block in CI.
---

# Shell

Read [`docs/style/shell.md`](../../../docs/style/shell.md) before writing.
It is the contract. This skill only points to it.

Before you commit a script:

1. Check that it opens with `#!/usr/bin/env bash`, a header that lists every input with its reason, and `set -euo pipefail`.
2. Check that every global is named once, `readonly`, with a comment, and that every block opens with a comment saying what it does and why.
3. Check that it removes every container, volume, network and cache it creates, and only those.
4. Run both checks and fix what they report:

       bash -n path/to/script.sh
       shellcheck path/to/script.sh

When a review settles a question the guide leaves open, add the answer to
`docs/style/shell.md` in the same change, with a BasisDB example.
