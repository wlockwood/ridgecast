import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import crypto from 'node:crypto';
import { fileURLToPath } from 'node:url';

import { checkGeneratedContent } from '../scripts/check-content.mjs';
import {
  validateManifest,
  transformDocument,
  generateSiteDocs,
} from '../scripts/lib/doc-transform.mjs';

function makeTempRepo() {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'ridgecast-docs-test-'));
  fs.mkdirSync(path.join(dir, 'docs', 'concepts'), { recursive: true });
  fs.mkdirSync(path.join(dir, 'docs', 'how-to'), { recursive: true });
  fs.mkdirSync(path.join(dir, 'docs', 'screenshots'), { recursive: true });
  fs.mkdirSync(path.join(dir, 'docs', 'branding'), { recursive: true });
  fs.mkdirSync(path.join(dir, 'website', 'src', 'content', 'docs'), { recursive: true });
  fs.mkdirSync(path.join(dir, 'website', 'public'), { recursive: true });
  return dir;
}

function sha256(filePath) {
  return crypto.createHash('sha256').update(fs.readFileSync(filePath)).digest('hex');
}

test('canonical page and source-file links share the build revision and internal plans stay private', () => {
  const repoRoot = fileURLToPath(new URL('../../', import.meta.url));
  const manifest = JSON.parse(fs.readFileSync(path.join(repoRoot, 'website/content-manifest.json'), 'utf8'));
  manifest.sourceRevision = 'abcdef1234567890abcdef1234567890abcdef12';
  validateManifest(manifest, repoRoot);

  const catalog = manifest.pages.find((page) => page.source === 'docs/reference/lidar-source-catalog.md');
  const catalogOut = transformDocument(catalog, manifest, repoRoot);
  const buildUrl = `https://github.com/${manifest.repository}/blob/${manifest.sourceRevision}/`;
  assert.ok(catalogOut.includes(`editUrl: "${buildUrl}${catalog.source}"`));
  const sources = [
    'resources/sources/lidar_sources.json',
    'resources/sources/lidar_sources.schema.json',
    'resources/sources/us-lidar-dsm-sources-by-state.json',
    'tools/import-lidar-state-catalog.py',
  ];
  for (const source of sources) {
    assert.ok(catalogOut.includes(`](${buildUrl}${source})`), `Expected build revision for ${source}`);
  }

  const tutorial = manifest.pages.find((page) => page.source === 'docs/tutorials/plan-your-first-network.md');
  const tutorialOut = transformDocument(tutorial, manifest, repoRoot);
  assert.ok(tutorialOut.includes(`](${buildUrl}example-seattlenet.yaml)`));

  const rmImport = manifest.pages.find((page) => page.source === 'docs/how-to/import-radio-mobile-network.md');
  const rmImportOut = transformDocument(rmImport, manifest, repoRoot);
  for (const name of ['Unit', 'System', 'NetData', 'Network']) {
    assert.ok(rmImportOut.includes(`](${buildUrl}example-rm-imports/seattlenet_${name}.csv)`));
  }

  const coverage = manifest.pages.find((page) => page.source === 'docs/concepts/coverage.md');
  const coverageOut = transformDocument(coverage, manifest, repoRoot);
  assert.ok(!coverageOut.includes('coverage-cache-implementation-plan.md'));
});

test('rewrites relative, reference, directory-index, parent project, glossary anchor, and HTML img links while preserving code blocks', () => {
  const repoRoot = makeTempRepo();
  fs.writeFileSync(path.join(repoRoot, 'CONTRIBUTING.md'), '# Contributing\n\nSee [Guide](docs/README.md).\n');
  fs.writeFileSync(path.join(repoRoot, 'docs', 'README.md'), '<p align="center">\n  <img src="branding/logo-with-name.png" alt="RidgeCast" width="200">\n</p>\n\n# RidgeCast documentation\n\nSee [Concepts](concepts/) and [Glossary](glossary.md#fade-margin).\n');
  fs.writeFileSync(path.join(repoRoot, 'docs', 'glossary.md'), '# Glossary\n\n## Fade margin\n\nHeadroom in dB.\n');
  fs.writeFileSync(path.join(repoRoot, 'docs', 'concepts', 'README.md'), '# Concepts\n\nRead [Contributing](../../CONTRIBUTING.md).\n');
  fs.writeFileSync(
    path.join(repoRoot, 'docs', 'how-to', 'sample.md'),
    [
      '# Sample guide',
      '',
      'See [Concepts index][concepts-ref] and [Glossary entry](../glossary.md#fade-margin).',
      '',
      '![Workspace](../screenshots/planning-workspace.png)',
      '',
      '```markdown',
      'Do not rewrite [fake](../missing.md) or ![img](../screenshots/missing.png) or <img src="branding/fake.png"> inside fenced code.',
      '```',
      '',
      'Inline `[not-a-link](../missing.md)` also stays untouched.',
      '',
      '[concepts-ref]: ../concepts/',
      '',
    ].join('\n'),
  );
  fs.writeFileSync(path.join(repoRoot, 'docs', 'screenshots', 'planning-workspace.png'), 'PNG');
  fs.writeFileSync(path.join(repoRoot, 'docs', 'branding', 'logo-with-name.png'), 'PNG');

  const manifest = {
    docsRoot: 'docs',
    repository: 'wlockwood/ridgecast',
    channel: 'development',
    versionLabel: 'Development snapshot (0.4.1-dev)',
    sourceRevision: 'deadbeef',
    sourceRevisionShort: 'deadbeef',
    verifiedReleaseTag: null,
    excludedPatterns: ['docs/coverage-cache-implementation-plan.md', 'amateur/**'],
    sourceLinks: {},
    assets: [
      {
        source: 'docs/branding/logo-with-name.png',
        publicTarget: 'generated-doc-assets/branding/logo-with-name.png',
      },
      {
        source: 'docs/screenshots/planning-workspace.png',
        publicTarget: 'generated-doc-assets/screenshots/planning-workspace.png',
      },
    ],
    pages: [
      { source: 'docs/README.md', slug: 'docs', title: 'RidgeCast documentation', section: 'index', search: true },
      { source: 'docs/glossary.md', slug: 'docs/glossary', title: 'Glossary', section: 'reference', search: true },
      { source: 'docs/concepts/README.md', slug: 'docs/concepts', title: 'Concepts', section: 'models', search: true },
      { source: 'docs/how-to/sample.md', slug: 'docs/how-to/sample', title: 'Sample guide', section: 'tasks', search: true },
      { source: 'CONTRIBUTING.md', slug: 'docs/project/contributing', title: 'Contributing', section: 'project', search: false },
    ],
  };

  validateManifest(manifest, repoRoot);

  const readmePage = manifest.pages[0];
  const readmeOut = transformDocument(readmePage, manifest, repoRoot, '/ridgecast');
  assert.match(readmeOut, /pagefind: true/);
  assert.match(readmeOut, /src="\/ridgecast\/generated-doc-assets\/branding\/logo-with-name\.png"/);
  assert.match(readmeOut, /\[Concepts\]\(\/ridgecast\/docs\/concepts\/\)/);
  assert.match(readmeOut, /\[Glossary\]\(\/ridgecast\/docs\/glossary\/#fade-margin\)/);
  assert.doesNotMatch(readmeOut, /^# RidgeCast documentation$/m);

  const samplePage = manifest.pages[3];
  const sampleOut = transformDocument(samplePage, manifest, repoRoot, '/ridgecast');
  assert.match(sampleOut, /\[concepts-ref\]: \/ridgecast\/docs\/concepts\//);
  assert.match(sampleOut, /\[Glossary entry\]\(\/ridgecast\/docs\/glossary\/#fade-margin\)/);
  assert.match(
    sampleOut,
    /<a class="rc-screenshot-link" href="\/ridgecast\/generated-doc-assets\/screenshots\/planning-workspace\.png"[^>]*><img src="\/ridgecast\/generated-doc-assets\/screenshots\/planning-workspace\.png" alt="Workspace"/,
  );
  assert.match(sampleOut, /\[fake\]\(\.\.\/missing\.md\)/);
  assert.match(sampleOut, /`\[not-a-link\]\(\.\.\/missing\.md\)`/);

  const contribPage = manifest.pages[4];
  const contribOut = transformDocument(contribPage, manifest, repoRoot, '/ridgecast');
  assert.match(contribOut, /pagefind: false/);
  assert.match(contribOut, /\[Guide\]\(\/ridgecast\/docs\/\)/);
});

test('fails on missing target file or unapproved asset', () => {
  const repoRoot = makeTempRepo();
  fs.writeFileSync(path.join(repoRoot, 'docs', 'broken.md'), '# Broken\n\nSee [Missing](missing.md).\n');

  const manifest = {
    docsRoot: 'docs',
    repository: 'wlockwood/ridgecast',
    channel: 'development',
    versionLabel: 'Development snapshot',
    sourceRevision: 'deadbeef',
    sourceRevisionShort: 'deadbeef',
    verifiedReleaseTag: null,
    excludedPatterns: [],
    sourceLinks: {},
    assets: [],
    pages: [
      { source: 'docs/broken.md', slug: 'docs/broken', title: 'Broken', section: 'tasks', search: true },
    ],
  };

  assert.throws(() => transformDocument(manifest.pages[0], manifest, repoRoot, '/'), /Unresolved local link/);
});

test('rejects duplicate slugs and excluded runtime geodata, FCC records, or work logs', () => {
  const repoRoot = makeTempRepo();
  fs.writeFileSync(path.join(repoRoot, 'docs', 'a.md'), '# A\n');
  fs.writeFileSync(path.join(repoRoot, 'docs', 'b.md'), '# B\n');
  fs.writeFileSync(path.join(repoRoot, 'docs', 'coverage-cache-implementation-plan.md'), '# Work log\n');

  assert.throws(
    () =>
      validateManifest(
        {
          docsRoot: 'docs',
          excludedPatterns: ['docs/coverage-cache-implementation-plan.md', 'amateur/**'],
          sourceLinks: {},
          assets: [],
          pages: [
            { source: 'docs/a.md', slug: 'docs/dup', title: 'A', section: 'tasks', search: true },
            { source: 'docs/b.md', slug: 'docs/dup', title: 'B', section: 'tasks', search: true },
          ],
        },
        repoRoot,
      ),
    /Duplicate slug/,
  );

  assert.throws(
    () =>
      validateManifest(
        {
          docsRoot: 'docs',
          excludedPatterns: ['docs/coverage-cache-implementation-plan.md', 'amateur/**'],
          sourceLinks: {},
          assets: [],
          pages: [
            {
              source: 'docs/coverage-cache-implementation-plan.md',
              slug: 'docs/worklog',
              title: 'Work log',
              section: 'project',
              search: false,
            },
          ],
        },
        repoRoot,
      ),
    /Excluded source/,
  );
});

test('generation is deterministic across two runs and never modifies canonical source files', () => {
  const repoRoot = makeTempRepo();
  const docPath = path.join(repoRoot, 'docs', 'README.md');
  fs.writeFileSync(docPath, '# RidgeCast documentation\n\nHello.\n');
  const beforeHash = sha256(docPath);

  const manifest = {
    docsRoot: 'docs',
    repository: 'wlockwood/ridgecast',
    channel: 'development',
    versionLabel: 'Development snapshot',
    sourceRevision: 'deadbeef',
    sourceRevisionShort: 'deadbeef',
    verifiedReleaseTag: null,
    excludedPatterns: [],
    sourceLinks: {},
    assets: [],
    pages: [
      { source: 'docs/README.md', slug: 'docs', title: 'RidgeCast documentation', section: 'index', search: true },
    ],
  };

  const outDocsDir = path.join(repoRoot, 'website', 'src', 'content', 'docs');
  const outAssetsDir = path.join(repoRoot, 'website', 'public', 'generated-doc-assets');

  generateSiteDocs({ repoRoot, manifest, outDocsDir, outAssetsDir, basePath: '/' });
  const firstRun = fs.readFileSync(path.join(outDocsDir, 'docs', 'index.md'), 'utf8');

  generateSiteDocs({ repoRoot, manifest, outDocsDir, outAssetsDir, basePath: '/' });
  const secondRun = fs.readFileSync(path.join(outDocsDir, 'docs', 'index.md'), 'utf8');

  assert.equal(sha256(docPath), beforeHash);
  assert.equal(firstRun, secondRun);
});

test('requires new canonical Markdown to be listed for publication or explicitly excluded', () => {
  const repoRoot = makeTempRepo();
  fs.writeFileSync(path.join(repoRoot, 'docs', 'README.md'), '# RidgeCast documentation\n');
  fs.writeFileSync(path.join(repoRoot, 'docs', 'screenshots', 'sample.png'), 'PNG');
  const nestedGuide = path.join(repoRoot, 'docs', 'how-to', 'advanced');
  fs.mkdirSync(nestedGuide);
  fs.writeFileSync(path.join(nestedGuide, 'new-guide.md'), '# New guide\n');

  const manifest = {
    docsRoot: 'docs',
    excludedPatterns: [],
    pages: [
      { source: 'docs/README.md', slug: 'docs', title: 'RidgeCast documentation', section: 'index' },
    ],
  };

  assert.throws(() => validateManifest(manifest, repoRoot), /docs\/how-to\/advanced\/new-guide\.md/);

  manifest.excludedPatterns.push('docs/how-to/advanced/new-guide.md');
  assert.doesNotThrow(() => validateManifest(manifest, repoRoot));
});

test('reports stale and leftover generated content without modifying it', () => {
  const repoRoot = makeTempRepo();
  const websiteRoot = path.join(repoRoot, 'website');
  const outDocsDir = path.join(websiteRoot, 'src', 'content', 'docs');
  const outAssetsDir = path.join(websiteRoot, 'public', 'generated-doc-assets');
  const docPath = path.join(repoRoot, 'docs', 'README.md');
  const assetPath = path.join(repoRoot, 'docs', 'screenshots', 'sample.png');
  const basePath = '/preview';
  const manifest = {
    docsRoot: 'docs',
    repository: 'wlockwood/ridgecast',
    sourceRevision: 'deadbeef',
    pages: [
      { source: 'docs/README.md', slug: 'docs', title: 'RidgeCast documentation', section: 'index' },
    ],
    assets: [{ source: 'docs/screenshots/sample.png', publicTarget: 'generated-doc-assets/sample.png' }],
  };
  fs.writeFileSync(docPath, '# RidgeCast documentation\n\nSee [the index](README.md).\n');
  fs.writeFileSync(assetPath, Buffer.from([0x61, 0xfe]));

  generateSiteDocs({ repoRoot, manifest, outDocsDir, outAssetsDir, basePath });
  assert.deepEqual(checkGeneratedContent({ repoRoot, websiteRoot, manifest, basePath }), []);

  const generatedDocPath = path.join(outDocsDir, 'docs', 'index.md');
  const generatedAssetPath = path.join(outAssetsDir, 'sample.png');
  const generatedDoc = fs.readFileSync(generatedDocPath);
  const generatedAsset = fs.readFileSync(generatedAssetPath);
  fs.appendFileSync(docPath, '\nA canonical edit.\n');
  fs.writeFileSync(assetPath, Buffer.from([0x61, 0xff]));
  fs.writeFileSync(path.join(outDocsDir, 'docs', 'old-guide.md'), '# Removed guide\n');

  const failures = checkGeneratedContent({ repoRoot, websiteRoot, manifest, basePath }).join('\n');
  assert.match(failures, /Stale generated doc.*docs\/README\.md/);
  assert.match(failures, /Stale generated asset.*generated-doc-assets\/sample\.png/);
  assert.match(failures, /Unexpected generated artifact.*old-guide\.md/);
  assert.deepEqual(fs.readFileSync(generatedDocPath), generatedDoc);
  assert.deepEqual(fs.readFileSync(generatedAssetPath), generatedAsset);
});
