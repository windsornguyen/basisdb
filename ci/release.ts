//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

import {
  and,
  command,
  eq,
  format,
  github,
  job,
  workflow,
  type GitHubWorkflowStep,
  type WorkflowCommand,
} from '@dedalus-labs/hollywood';

const ubuntu = 'ubuntu-24.04';
const checkoutV7 = 'actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1';
const setupNodeV6 = 'actions/setup-node@249970729cb0ef3589644e2896645e5dc5ba9c38';
const setupJavaV5 = 'actions/setup-java@b6effb05e454b25005698d916606bdc6ffcbf961';
const rustCacheV2 = 'Swatinem/rust-cache@d1527c8f67ef9af357290475d4af4b0fab8f12e0';
const installActionV2 = 'taiki-e/install-action@073e1fd0bc889c9aee68dbaaa927cde1b5653a83';
const typosV1 = 'crate-ci/typos@53821664afd79bb88fcdd22fdc2f49d8d3f6cac9';
const releasePleaseV4 =
  'googleapis/release-please-action@5c625bfb5d1ff62eadeeb3772007f7f66fdcf071';

function run(file: string, ...args: readonly string[]): WorkflowCommand {
  return command({file, args});
}

function cargo(...args: readonly string[]): WorkflowCommand {
  return run('cargo', ...args);
}

function npm(...args: readonly string[]): WorkflowCommand {
  return run('npm', ...args);
}

function checkout(fetchDepth = 1): GitHubWorkflowStep {
  return {uses: checkoutV7, with: {'persist-credentials': false, 'fetch-depth': fetchDepth}};
}

const aptUpdate: GitHubWorkflowStep = {run: run('sudo', 'apt-get', 'update', '-qq')};

function aptInstall(name: string): GitHubWorkflowStep {
  return {run: run('sudo', 'apt-get', 'install', '--yes', '-qq', name)};
}

// basisdb-proto's build script and the console's client generator both run protoc.
const protoc: readonly GitHubWorkflowStep[] = [aptUpdate, aptInstall('protobuf-compiler')];

/** Verifies every push, pull request and daily advisory scan, and cuts releases from main. */
export const release = workflow({
  name: 'Release',
  on: {
    push: {branches: ['main']},
    pull_request: {},
    // Advisories land without code changes, so the checks also run daily.
    schedule: [{cron: '0 2 * * *'}],
  },
  concurrency: {
    group: format('{0}-{1}', github.workflow, github.ref),
    'cancel-in-progress': false,
  },
  permissions: {contents: 'read'},
  jobs: {
    rust: job({
      name: 'Rust',
      'runs-on': ubuntu,
      steps: [
        checkout(),
        ...protoc,
        // Installs the toolchain rust-toolchain.toml pins.
        {run: run('rustup', 'toolchain', 'install')},
        {uses: rustCacheV2},
        {name: 'Format', run: cargo('fmt', '--all', '--', '--check')},
        {
          name: 'Lint',
          run: cargo('clippy', '--workspace', '--all-targets', '--locked', '--', '-D', 'warnings'),
        },
        {name: 'Test', run: cargo('test', '--workspace', '--locked')},
        {name: 'Docs', run: cargo('doc', '--workspace', '--no-deps', '--locked')},
        {uses: installActionV2, with: {tool: 'cargo-deny'}},
        {name: 'Dependencies', run: cargo('deny', 'check')},
        {name: 'Spelling', uses: typosV1, with: {config: 'typos.toml'}},
        {name: 'License headers', run: run('ci/check-headers.sh')},
      ],
    }),
    console: job({
      name: 'Console',
      'runs-on': ubuntu,
      steps: [
        // commitlint reads the pull request's commits from history.
        checkout(0),
        {uses: setupNodeV6, with: {'node-version': 24}},
        ...protoc,
        {run: npm('ci', '--prefix', 'console')},
        {name: 'Audit', run: npm('audit', '--prefix', 'console')},
        {run: npm('run', '--prefix', 'console', 'generate')},
        {name: 'Generated client', run: run('git', 'diff', '--exit-code', '--', 'console/src/gen')},
        {name: 'Test', run: npm('test', '--prefix', 'console')},
        {name: 'Build', run: npm('run', '--prefix', 'console', 'build')},
        {run: npm('ci')},
        {name: 'Workflows', run: npm('run', 'check:workflows')},
        {
          name: 'Commits',
          if: eq(github.eventName, 'pull_request'),
          // On the pull request's merge commit, the first parent is the base.
          run: run('npx', 'commitlint', '--from', 'HEAD^1', '--to', 'HEAD', '--verbose'),
        },
      ],
    }),
    jepsen: job({
      name: 'Jepsen',
      'runs-on': ubuntu,
      steps: [
        checkout(),
        {uses: setupJavaV5, with: {distribution: 'temurin', 'java-version': 21}},
        aptUpdate,
        aptInstall('leiningen'),
        {name: 'Check', run: run('lein', 'check'), 'working-directory': 'tests/jepsen'},
      ],
    }),
    release: job({
      name: 'Release',
      'runs-on': ubuntu,
      needs: ['rust', 'console', 'jepsen'],
      if: and(eq(github.eventName, 'push'), eq(github.ref, 'refs/heads/main')),
      permissions: {contents: 'write', 'pull-requests': 'write'},
      steps: [{uses: releasePleaseV4}],
    }),
  },
});
