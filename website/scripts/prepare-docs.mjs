import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { generateSiteDocs } from './lib/doc-transform.mjs';
import { resolveSiteEnv, resolveSourceRevision } from './lib/site-defaults.mjs';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const websiteRoot = path.resolve(__dirname, '..');
const repoRoot = path.resolve(websiteRoot, '..');
const manifestPath = path.join(websiteRoot, 'content-manifest.json');

const manifest = JSON.parse(fs.readFileSync(manifestPath, 'utf8'));
manifest.sourceRevision = resolveSourceRevision(manifest.sourceRevision);
const { base: basePath } = resolveSiteEnv();

const result = generateSiteDocs({
  repoRoot,
  manifest,
  outDocsDir: path.join(websiteRoot, 'src', 'content', 'docs'),
  outAssetsDir: path.join(websiteRoot, 'public', 'generated-doc-assets'),
  basePath,
});

console.log(
  `Prepared ${result.pagesCount} documentation pages and ${result.assetsCount} assets (base="${basePath}").`,
);
