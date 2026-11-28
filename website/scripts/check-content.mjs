import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import {
  isExcludedSource,
  outputPathForPage,
  transformDocument,
  validateManifest,
} from './lib/doc-transform.mjs';
import { resolveSiteEnv, resolveSourceRevision } from './lib/site-defaults.mjs';

function walkFiles(dir) {
  if (!fs.existsSync(dir)) return [];
  const entries = fs.readdirSync(dir, { withFileTypes: true });
  const files = [];
  for (const entry of entries) {
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) {
      files.push(...walkFiles(full));
    } else {
      files.push(full);
    }
  }
  return files;
}

export function checkGeneratedContent({ repoRoot, websiteRoot, manifest, basePath = '/' }) {
  validateManifest(manifest, repoRoot);

  const outDocsDir = path.join(websiteRoot, 'src', 'content', 'docs');
  const publicDir = path.join(websiteRoot, 'public');
  const failures = [];
  const expectedFiles = new Set();

  for (const page of manifest.pages) {
    const expectedFile = outputPathForPage(page, outDocsDir);
    expectedFiles.add(expectedFile);
    if (!fs.existsSync(expectedFile)) {
      failures.push(`Missing generated doc file: ${path.relative(websiteRoot, expectedFile)}`);
      continue;
    }
    const expectedContent = Buffer.from(transformDocument(page, manifest, repoRoot, basePath), 'utf8');
    if (!fs.readFileSync(expectedFile).equals(expectedContent)) {
      failures.push(`Stale generated doc for ${page.source}`);
    }
  }

  for (const asset of manifest.assets || []) {
    const expectedAsset = path.resolve(publicDir, asset.publicTarget);
    expectedFiles.add(expectedAsset);
    if (!fs.existsSync(expectedAsset)) {
      failures.push(`Missing generated asset: ${asset.publicTarget}`);
      continue;
    }
    const expectedContent = fs.readFileSync(path.resolve(repoRoot, asset.source));
    if (!fs.readFileSync(expectedAsset).equals(expectedContent)) {
      failures.push(`Stale generated asset ${asset.publicTarget}`);
    }
  }

  const generatedFiles = [
    ...walkFiles(path.join(outDocsDir, 'docs')),
    ...walkFiles(path.join(publicDir, 'generated-doc-assets')),
  ];

  for (const file of generatedFiles) {
    const rel = path.relative(websiteRoot, file).replace(/\\/g, '/');
    if (isExcludedSource(rel, manifest.excludedPatterns || [])) {
      failures.push(`Excluded artifact found in generated output: ${rel}`);
    } else if (!expectedFiles.has(file)) {
      failures.push(`Unexpected generated artifact ${rel}`);
    }
  }

  return failures;
}

if (import.meta.main) {
  const websiteRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
  const repoRoot = path.resolve(websiteRoot, '..');
  const manifest = JSON.parse(fs.readFileSync(path.join(websiteRoot, 'content-manifest.json'), 'utf8'));
  manifest.sourceRevision = resolveSourceRevision(manifest.sourceRevision);
  const { base: basePath } = resolveSiteEnv();
  const failures = checkGeneratedContent({ repoRoot, websiteRoot, manifest, basePath });

  if (failures.length > 0) {
    for (const msg of failures) {
      console.error(`ERROR: ${msg}`);
    }
    console.error('Run npm run prepare:docs with the same ASTRO_BASE and GITHUB_SHA to regenerate the files.');
    process.exit(1);
  }

  console.log(
    `Verified ${manifest.pages.length} generated pages and ${(manifest.assets || []).length} assets against their canonical sources.`,
  );
}
