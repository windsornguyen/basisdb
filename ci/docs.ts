//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

import {command, job, workflow} from '@dedalus-labs/hollywood';

const checkoutV6 = 'actions/checkout@df4cb1c069e1874edd31b4311f1884172cec0e10';
const setupPythonV6 = 'actions/setup-python@5fda3b95a4ea91299a34e894583c3862153e4b97';
const uploadPagesArtifactV4 =
  'actions/upload-pages-artifact@7b1f4a764d45c48632c6b24a0339c27f5614fb0b';
const deployPagesV4 = 'actions/deploy-pages@cd2ce8fcbc39b97be8ca5fce6e763baed58fa128';

// The site is built from these files, so a change to any of them rebuilds it.
const docsPaths = ['docs/**', 'mkdocs.yml'] as const;

export default workflow({
  name: 'Docs',
  on: {
    push: {branches: ['main'], paths: docsPaths},
    pull_request: {branches: ['main'], paths: docsPaths},
    workflow_dispatch: {},
  },
  concurrency: {group: 'pages', 'cancel-in-progress': false},
  permissions: {contents: 'read'},
  jobs: {
    build: job({
      name: 'Build',
      'runs-on': 'ubuntu-24.04',
      steps: [
        {uses: checkoutV6, with: {'persist-credentials': false}},
        {uses: setupPythonV6, with: {'python-version': '3.13'}},
        {
          name: 'Install docs dependencies',
          run: command({file: 'python', args: ['-m', 'pip', 'install', '-r', 'docs/requirements.txt']}),
        },
        {
          name: 'Build docs',
          run: command({file: 'python', args: ['-m', 'mkdocs', 'build', '--strict', '-f', 'mkdocs.yml']}),
        },
        {name: 'Upload pages artifact', uses: uploadPagesArtifactV4, with: {path: 'site'}},
      ],
    }),
    deploy: job({
      name: 'Deploy',
      needs: 'build',
      if: "github.event_name == 'push' && github.ref == 'refs/heads/main'",
      'runs-on': 'ubuntu-24.04',
      permissions: {pages: 'write', 'id-token': 'write'},
      environment: {name: 'github-pages', url: '${{ steps.deployment.outputs.page_url }}'},
      steps: [{id: 'deployment', name: 'Deploy to GitHub Pages', uses: deployPagesV4}],
    }),
  },
});
