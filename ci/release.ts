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
  matrix,
  needsOutput,
  secret,
  stepOutput,
  unsafeShell,
  workflow,
  type GitHubWorkflowStep,
  type WorkflowCommand,
} from '@dedalus-labs/hollywood';

const ubuntu = 'ubuntu-24.04';
const checkoutV7 = 'actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1';
const setupNodeV6 = 'actions/setup-node@249970729cb0ef3589644e2896645e5dc5ba9c38';
const setupGoV7 = 'actions/setup-go@d8cbb8045d7f43706b9177cceb36c1f91a6644d5';
const setupJavaV5 = 'actions/setup-java@b6effb05e454b25005698d916606bdc6ffcbf961';
const rustCacheV2 = 'Swatinem/rust-cache@d1527c8f67ef9af357290475d4af4b0fab8f12e0';
// .cargo/config.toml moves intermediates out of target, so the cache saves them from here.
const buildDir = '~/.cargo/build';
const installActionV2 = 'taiki-e/install-action@073e1fd0bc889c9aee68dbaaa927cde1b5653a83';
const typosV1 = 'crate-ci/typos@53821664afd79bb88fcdd22fdc2f49d8d3f6cac9';
const setupUvV10 = 'astral-sh/setup-uv@1db35dd8eee11c5894872e0b383ae6c406cf738d';
const createAppTokenV3 =
  'actions/create-github-app-token@bcd2ba49218906704ab6c1aa796996da409d3eb1';
const releasePleaseV4 =
  'googleapis/release-please-action@5c625bfb5d1ff62eadeeb3772007f7f66fdcf071';
const uploadArtifactV7 = 'actions/upload-artifact@cf430e030ddbb5b0abf93d22962f4752f3646cd9';
const downloadArtifactV8 = 'actions/download-artifact@9000827ccba6bdab643e8b6fd33ac0654aef8333';
// Matches cargo-dist-version in dist-workspace.toml.
const dist = 'cargo-dist@0.34.0';
// Official TLA+ tools release checked by ci/check-models.sh.
const tla2toolsUrl =
  'https://github.com/tlaplus/tlaplus/releases/download/v1.7.4/tla2tools.jar';
const tla2toolsSha256 = '936a262061c914694dfd669a543be24573c45d5aa0ff20a8b96b23d01e050e88';
const tla2toolsPath = '/tmp/tla/tla2tools.jar';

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

const releaseTag = needsOutput<string>('release', 'tag');
const target = matrix<string>('target');
const distDir = 'target/distrib';
const distBuild = ['--profile', 'dist', '--locked', '--target', target, '-p', 'basisdb'] as const;

function bdb(...args: readonly string[]): WorkflowCommand {
  return cargo('run', ...distBuild, '--', ...args);
}

/** Each target builds natively on its own runner, so no job cross-compiles. */
const binaryTargets = [
  {target: 'x86_64-unknown-linux-gnu', runner: ubuntu},
  {target: 'aarch64-unknown-linux-gnu', runner: 'ubuntu-24.04-arm'},
  {target: 'aarch64-apple-darwin', runner: 'macos-15'},
];

/** Builds one archive per target with dist and attaches it to the release. */
const binaries = job({
  name: format('Binaries ({0})', target),
  'runs-on': matrix<string>('runner'),
  needs: ['release'],
  if: eq(needsOutput('release', 'created'), 'true'),
  permissions: {contents: 'write'},
  strategy: {matrix: {include: binaryTargets}},
  steps: [
    checkout(),
    {uses: installActionV2, with: {tool: `protoc,${dist}`}},
    {run: run('rustup', 'toolchain', 'install')},
    // dist then reuses this build, so the pages describe the archived binary.
    {name: 'Build', run: cargo('build', ...distBuild)},
    {name: 'Man pages', run: bdb('generate', 'man', 'man')},
    ...['bash', 'fish', 'zsh'].map(
      (shell): GitHubWorkflowStep => ({
        name: `Completions (${shell})`,
        run: bdb('generate', 'completions', shell, 'completions'),
      }),
    ),
    {
      name: 'Archive',
      env: {TARGET: target, TAG: releaseTag},
      shell: 'bash',
      // The global job merges every target's manifest to write the installer and sha256.sum.
      run: unsafeShell(
        'dist build --artifacts=local --target="$TARGET" --tag="$TAG" --output-format=json > "$TARGET-dist-manifest.json"',
      ),
    },
    {
      uses: uploadArtifactV7,
      with: {name: format('manifest-{0}', target), path: format('{0}-dist-manifest.json', target)},
    },
    {
      name: 'Upload',
      env: {GH_TOKEN: github.token},
      run: run(
        'gh',
        'release',
        'upload',
        releaseTag,
        format('{0}/basisdb-{1}.tar.xz', distDir, target),
        format('{0}/basisdb-{1}.tar.xz.sha256', distDir, target),
      ),
    },
  ],
});

/** Writes the shell installer and sha256.sum from every target's manifest. */
const installer = job({
  name: 'Installer',
  'runs-on': ubuntu,
  needs: ['release', 'binaries'],
  permissions: {contents: 'write'},
  steps: [
    checkout(),
    {uses: installActionV2, with: {tool: dist}},
    {
      uses: downloadArtifactV8,
      with: {pattern: 'manifest-*', path: distDir, 'merge-multiple': true},
    },
    {name: 'Installer', run: run('dist', 'build', '--artifacts=global', format('--tag={0}', releaseTag))},
    {
      name: 'Upload',
      env: {GH_TOKEN: github.token},
      run: run(
        'gh',
        'release',
        'upload',
        releaseTag,
        `${distDir}/basisdb-installer.sh`,
        `${distDir}/sha256.sum`,
      ),
    },
  ],
});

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
        {uses: rustCacheV2, with: {'cache-directories': buildDir}},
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
        {name: 'Spec properties', run: run('ci/check-properties.sh')},
        {uses: setupUvV10},
        {name: 'Driver lint', run: run('uvx', 'ruff@0.16.8', 'check', 'tests/cluster/driver')},
      ],
    }),
    // The Go client's tests run against real nodes, so they build bdb first.
    go: job({
      name: 'Go',
      'runs-on': ubuntu,
      steps: [
        checkout(),
        ...protoc,
        {run: run('rustup', 'toolchain', 'install')},
        {uses: rustCacheV2, with: {'cache-directories': buildDir}},
        {uses: setupGoV7, with: {'go-version-file': 'go/go.mod', 'cache-dependency-path': 'go/go.sum'}},
        {name: 'Generate client', run: run('go/generate.sh')},
        {run: run('git', 'add', '--intent-to-add', 'go/gen')},
        {name: 'Generated client', run: run('git', 'diff', '--exit-code', '--', 'go/gen')},
        {name: 'Vet', run: run('go', 'vet', './...'), 'working-directory': 'go'},
        {name: 'Build bdb', run: cargo('build', '--locked', '--bin', 'bdb')},
        {
          name: 'Test',
          run: run('go', 'test', '-count=1', './...'),
          'working-directory': 'go',
          env: {BASISDB_BIN: '../target/debug/bdb'},
        },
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
        {
          name: 'Download TLC',
          run: run('curl', '-fsSL', '--create-dirs', '-o', tla2toolsPath, tla2toolsUrl),
        },
        {
          name: 'TLA+ models',
          env: {TLA2TOOLS_JAR: tla2toolsPath, TLA2TOOLS_SHA256: tla2toolsSha256},
          run: run('ci/check-models.sh'),
        },
      ],
    }),
    release: job({
      name: 'Release',
      'runs-on': ubuntu,
      needs: ['rust', 'console', 'jepsen'],
      if: and(eq(github.eventName, 'push'), eq(github.ref, 'refs/heads/main')),
      // The environment admits only main and holds the cind-bot key, so a fork or a
      // pull request can never mint a token from it.
      environment: 'release',
      permissions: {contents: 'write', 'pull-requests': 'write'},
      outputs: {
        created: stepOutput('release-please', 'release_created'),
        tag: stepOutput('release-please', 'tag_name'),
      },
      steps: [
        // A release PR opened with the workflow's own token starts no workflows, so
        // release-please acts as cind-bot and its release PRs run CI before they merge.
        {
          id: 'cind-token',
          uses: createAppTokenV3,
          with: {
            'app-id': '2516169',
            'private-key': secret('CIND_BOT_APP_PRIVATE_KEY'),
            'permission-contents': 'write',
            'permission-issues': 'write',
            'permission-metadata': 'read',
            'permission-pull-requests': 'write',
          },
        },
        {
          id: 'release-please',
          uses: releasePleaseV4,
          with: {token: stepOutput('cind-token', 'token')},
        },
        // Go resolves a module in go/ only from tags prefixed with its directory.
        {
          name: 'Go module tag',
          if: eq(stepOutput('release-please', 'release_created'), 'true'),
          env: {GH_TOKEN: stepOutput('cind-token', 'token')},
          run: run(
            'gh',
            'api',
            '--method=POST',
            format('repos/{0}/git/refs', github.repository),
            format('--raw-field=ref=refs/tags/go/{0}', stepOutput('release-please', 'tag_name')),
            format('--raw-field=sha={0}', github.sha),
          ),
        },
      ],
    }),
    binaries,
    installer,
  },
});
