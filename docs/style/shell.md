# Shell style

A shell script is code. It gets a file, a header, a linter and a reviewer like
the rest of BasisDB. This guide covers the Bash scripts that build images, run
test clusters, check commits and drive Jepsen. A reader should be able to
follow any script from its comments and names alone, and read the shell only
to check it.

The guide grows as the scripts do. When a review settles a question that the
guide doesn't answer, add the answer here with a BasisDB example.

## Give every script its own file

A script lives in a `.sh` file next to what it serves:
- `tests/cluster/` holds the scripts that build and exercise the Compose cluster.
- `tests/jepsen/scripts/` holds the Jepsen build steps.
- A skill's checks sit under its own `scripts/` directory.

A command long enough to need quoting rules gets a file, even if it is only a
few lines. A shell program inside a YAML `run:` block or a Rust string has no
linter, no line numbers in its errors, and no history of its own.

## Write one language per file

A script runs commands. It does not embed `python3 -c` or a `jq` program long
enough to need its own comments. When a script needs structured data, ask the
tool for machine-readable output and read one field from it. When the logic
needs real data structures, write it in Rust or Python instead.

## Start with the shebang, a header and `set`

Every script opens the same way:

```bash
#!/usr/bin/env bash
# Run Jepsen against the Compose cluster while killing and restarting a
# random voter. Run it by hand from any directory, one instance per Docker
# engine: the cluster's fixed subnet admits only one.
#
#   $1         Seconds of workload, default 60.
#   WORKLOAD   register (default), checked linearizable by Knossos, or
#              append, checked strict serializable by Elle.
set -euo pipefail
```

- **Shebang:** use `#!/usr/bin/env bash`. macOS ships Bash 3.2 as `/bin/bash`, and contributors run these scripts on Macs with a newer Bash on their `PATH`.
- **Header:** say what the script does and who runs it, in the present tense. Then list every input in an aligned block, in this order:
  1. positional arguments (`$1`, `$2`, `$@`),
  2. stdin,
  3. environment variables.

  Each input gets a reason: what it holds, and what breaks when it is wrong. Continuation lines align under the first word of the reason. A script with no inputs has no block.
- **`set -euo pipefail`:** an unset variable, a failed command, or a failed stage of a pipe then stops the script with its status. Where a failure is expected, say so on that line with `|| true` or an `if`.

## Pass input as arguments

Every value the caller knows reaches the script as an argument, on stdin or
in the environment. No value is pasted into the script's text. A path with a
space or a quote then arrives unchanged.

A variable the script needs from its environment is checked by name before
its first use:

```bash
: "${BASISDB_NODES:?set BASISDB_NODES to the replica client URLs}"
```

## Find files from the script, never from the caller

A script that touches repository files locates them from its own path, so it
behaves the same from any working directory:

```bash
CONFIG=$(cd "$(dirname "${BASH_SOURCE[0]}")/config" && pwd)
readonly CONFIG
```

Use `git rev-parse --show-toplevel` only in scripts that need Git anyway, such
as commit checks. A Docker build context has no `.git` directory.

## Name globals, then use the names

Right after `set`, one block names every global: the inputs, the constants and
the lists the script uses. Globals are `UPPER_SNAKE` and `readonly`, and each
one gets a comment saying what it holds.

```bash
# The Compose file that defines the three replicas and the driver.
readonly COMPOSE_FILE=$CONFIG/docker-compose.yaml

# The images a run needs. node-2 and node-3 share node-1's image.
readonly -a IMAGES=(node-1 driver)
```

A list goes in an array, so every use expands to the same words. Repeated flags
count as a list too:

```bash
readonly -a COMPOSE=(docker compose -p "basisdb-smoke-$$" -f "$COMPOSE_FILE")
"${COMPOSE[@]}" up -d --no-build node-1 node-2 node-3
```

When a global comes from a command's output, assign it first and mark it
`readonly` on its own line. `readonly X=$(cmd)` hides a failed `cmd` behind
`readonly`'s own success.

## Use functions to name steps

A pipeline that needs decoding gets a function whose name says what it
returns. Its comment says the same in one sentence. Its variables are `local`
and lowercase.

```bash
# Bad: the reader must decode jq to learn which node this names.
writer=$(jq -er '.writer | select(. == 1 or . == 2 or . == 3)' <<< "$acknowledged")
```

```bash
# Good: a named question, answered in one place.

# Print the replica that acknowledged the write described by the JSON in $1.
# The cluster has three replicas, so any other value is an error.
writer_of() {
  jq -er '.writer | select(. == 1 or . == 2 or . == 3)' <<< "$1"
}

WRITER=$(writer_of "$ACKNOWLEDGED")
readonly WRITER
```

A function that answers yes or no returns its answer as its exit status, and
its name reads as a question, such as `is_leader` or `has_image`. Define
functions after the globals and before the first step that calls them. A short
script of straight steps needs no functions.

## Comment every block

Split the body into blocks separated by blank lines, and open each block with a
comment saying what it does and why. The comment names the outcome, never the
mechanism. "Kill the leader so a new one must serve the read" says what
`stop -t 0 "node-$WRITER"` is for. "Stop the container" only repeats the code.

- Indent with two spaces.
- Put `then` and `do` on the same line as their `if`, `for` or `while`.
- Close each block on its own line.
- Break a long command at argument boundaries with a trailing `\`, and indent the continued lines by two spaces.
- Use `[[ ]]` for tests. These scripts are Bash, never POSIX `sh`.

## Report failures by name

An error goes to stderr as `error: <what is missing or wrong>`, and the script
exits with status 1. A missing tool exits with 127, the shell's own status for
"command not found":

```bash
if [[ ! -x "$VALIDATOR" ]]; then
  printf 'error: run npm ci at the repository root to install commitlint\n' >&2
  exit 127
fi
```

Use `printf` for any message that contains a variable. `echo` treats a leading
`-n` or a backslash differently from one shell to the next.

A search that finds nothing fails. It never prints an empty result for its
caller to misread. When the tool a script needs is missing, the script stops
and names it. It never switches to a different tool.

## Leave the host as you found it

A script that creates containers, volumes, networks or caches removes them
before it exits, on success and on failure. Register the cleanup with
`trap ... EXIT` before the first resource exists:

```bash
cleanup() {
  local status=$?
  if (( status != 0 )); then
    "${COMPOSE[@]}" logs >&2
  fi
  "${COMPOSE[@]}" down --volumes
}
trap cleanup EXIT
```

Clean up only what the script owns. Build hosts are shared, and a blanket
`docker builder prune` deletes other projects' caches. Give each resource a
name the script can find again, and remove it by that name. For a BuildKit
cache mount, set `id=basisdb-cargo-target` in the Dockerfile's
`--mount=type=cache`, then prune by that name with BuildKit's own filter:

```bash
docker buildx prune --force \
  --filter type=exec.cachemount --filter 'description~=basisdb-cargo-'
```

`tests/cluster/build.sh` does this for the cargo registry and target
directories.

## Check

```bash
bash -n path/to/script.sh
shellcheck path/to/script.sh
```

`bash -n` parses a script without running it. `shellcheck` finds unquoted
expansions, unused variables and similar bugs. Install it with
`brew install shellcheck` or your distribution's package. Run both on every
script you add or change, and fix what they report. Never silence a warning
with a directive.
