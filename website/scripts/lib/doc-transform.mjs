import crypto from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';
import { unified } from 'unified';
import remarkParse from 'remark-parse';
import remarkGfm from 'remark-gfm';
import { visit } from 'unist-util-visit';

const parser = unified().use(remarkParse).use(remarkGfm);

export function normalizeBasePrefix(basePath = '/') {
  const trimmed = String(basePath || '/').trim().replace(/^\/+|\/+$/g, '');
  return trimmed ? `/${trimmed}` : '';
}

export function normalizePosix(p) {
  return p.split(path.sep).join('/');
}

function globToRegex(pattern) {
  const escaped = pattern
    .replace(/[.+^${}()|[\]\\]/g, '\\$&')
    .replace(/\*\*/g, '<<<DOUBLE_STAR>>>')
    .replace(/\*/g, '[^/]*')
    .replace(/<<<DOUBLE_STAR>>>/g, '.*');
  return new RegExp(`^${escaped}$`, 'i');
}

export function isExcludedSource(repoRelPath, excludedPatterns = []) {
  const normalized = normalizePosix(repoRelPath).replace(/^\/+/, '');
  const builtinBlocked = [
    /(^|\/)amateur(\/|$)/i,
    /\.sqlite(-shm|-wal)?$/i,
    /(^|\/)worldpop_tiles(\/|$)/i,
    /(^|\/)terrain_config\.json$/i,
    /(^|\/)window_config\.json$/i,
    /(^|\/)node_sources\.json$/i,
    /(^|\/)network\.(json|yaml)$/i,
    /(^|\/)docs\/coverage-cache-implementation-plan\.md$/i,
    /(^|\/)docs\/development(\/|$)/i,
    /(^|\/)docs\/superpowers(\/|$)/i,
    /(^|\/)docs\/review\/mcp-limitations\.md$/i,
  ];
  if (builtinBlocked.some((re) => re.test(normalized))) {
    return true;
  }
  return excludedPatterns.some((pat) => globToRegex(pat).test(normalized));
}

function assertInsideRepo(repoRoot, targetPath) {
  const resolvedRoot = path.resolve(repoRoot);
  const resolvedTarget = path.resolve(targetPath);
  const rel = path.relative(resolvedRoot, resolvedTarget);
  if (rel.startsWith('..') || path.isAbsolute(rel)) {
    throw new Error(`Path escapes repository root: ${targetPath}`);
  }
  return normalizePosix(rel);
}

export function validateManifest(manifest, repoRoot) {
  if (!manifest || typeof manifest !== 'object') {
    throw new Error('Manifest must be a JSON object.');
  }
  if (!manifest.docsRoot || typeof manifest.docsRoot !== 'string') {
    throw new Error('Manifest must specify docsRoot.');
  }
  const docsRootAbs = path.resolve(repoRoot, manifest.docsRoot);
  assertInsideRepo(repoRoot, docsRootAbs);
  if (!fs.existsSync(docsRootAbs)) {
    throw new Error(`Missing docsRoot directory: ${manifest.docsRoot}`);
  }
  if (!Array.isArray(manifest.pages) || manifest.pages.length === 0) {
    throw new Error('Manifest must define a non-empty pages array.');
  }

  const seenSlugs = new Set();
  const seenSources = new Set();
  const excludedPatterns = manifest.excludedPatterns || [];

  for (const page of manifest.pages) {
    if (!page.source || !page.slug || !page.title || !page.section) {
      throw new Error(`Invalid manifest page entry: ${JSON.stringify(page)}`);
    }
    if (page.slug.startsWith('/') || page.slug.endsWith('/')) {
      throw new Error(`Slug must not have leading or trailing slashes: ${page.slug}`);
    }
    if (page.slug !== 'docs' && !page.slug.startsWith('docs/')) {
      throw new Error(`Slug must include docs/ prefix (or equal "docs"): ${page.slug}`);
    }
    if (seenSlugs.has(page.slug)) {
      throw new Error(`Duplicate slug in manifest: ${page.slug}`);
    }
    seenSlugs.add(page.slug);

    if (seenSources.has(page.source)) {
      throw new Error(`Duplicate source in manifest: ${page.source}`);
    }
    seenSources.add(page.source);

    if (isExcludedSource(page.source, excludedPatterns)) {
      throw new Error(`Excluded source cannot be published: ${page.source}`);
    }
    const absSource = path.resolve(repoRoot, page.source);
    assertInsideRepo(repoRoot, absSource);
    if (!fs.existsSync(absSource)) {
      throw new Error(`Missing page source file: ${page.source}`);
    }
  }

  const unlistedDocuments = fs.readdirSync(docsRootAbs, { recursive: true, withFileTypes: true })
    .filter((entry) => entry.isFile() && /\.md$/i.test(entry.name))
    .map((entry) => assertInsideRepo(repoRoot, path.join(entry.parentPath, entry.name)))
    .filter((source) => !seenSources.has(source) && !isExcludedSource(source, excludedPatterns))
    .sort();
  if (unlistedDocuments.length > 0) {
    throw new Error(
      `List each canonical Markdown file below in manifest pages or excludedPatterns.\n${unlistedDocuments.join('\n')}`,
    );
  }

  for (const asset of manifest.assets || []) {
    if (!asset.source || !asset.publicTarget) {
      throw new Error(`Invalid manifest asset entry: ${JSON.stringify(asset)}`);
    }
    if (isExcludedSource(asset.source, excludedPatterns)) {
      throw new Error(`Excluded asset cannot be published: ${asset.source}`);
    }
    const absAsset = path.resolve(repoRoot, asset.source);
    assertInsideRepo(repoRoot, absAsset);
    if (!fs.existsSync(absAsset)) {
      throw new Error(`Missing asset source file: ${asset.source}`);
    }
  }

  for (const [relPath, revision] of Object.entries(manifest.sourceLinks || {})) {
    const absPath = path.resolve(repoRoot, relPath);
    assertInsideRepo(repoRoot, absPath);
    if (!fs.existsSync(absPath)) {
      throw new Error(`Missing sourceLinks target in repo: ${relPath}`);
    }
    if (revision !== 'current' && (typeof revision !== 'string' || !/^[0-9a-f]{40}$/.test(revision))) {
      throw new Error(`sourceLinks revision must be "current" or a full commit SHA for ${relPath}`);
    }
    if (!manifest.repository || !manifest.sourceRevision) {
      throw new Error('sourceLinks require a repository and sourceRevision.');
    }
  }
}

function extractNodeText(node) {
  if (!node) return '';
  if (typeof node.value === 'string') return node.value;
  if (Array.isArray(node.children)) {
    return node.children.map(extractNodeText).join('');
  }
  return '';
}

function githubSlug(text) {
  return text
    .trim()
    .toLowerCase()
    .replace(/[^\p{L}\p{N}\s-]/gu, '')
    .replace(/\s+/g, '-');
}

function isExternalOrFragment(url) {
  return /^(https?:\/\/|mailto:|tel:|#)/i.test(url);
}

function splitUrlAndFragment(rawUrl) {
  const hashIndex = rawUrl.indexOf('#');
  if (hashIndex === -1) {
    return { pathPart: rawUrl, fragment: '' };
  }
  return {
    pathPart: rawUrl.slice(0, hashIndex),
    fragment: rawUrl.slice(hashIndex),
  };
}

function sourceBlobUrl(manifest, repoRel, revision = manifest.sourceRevision) {
  return `https://github.com/${manifest.repository}/blob/${revision}/${repoRel}`;
}

function resolvePageTarget(fromSource, rawTarget, manifest, repoRoot, basePrefix) {
  const decoded = decodeURIComponent(rawTarget);
  const { pathPart, fragment } = splitUrlAndFragment(decoded);
  if (!pathPart) {
    return fragment || rawTarget;
  }

  const fromDir = path.dirname(path.resolve(repoRoot, fromSource));
  const candidateAbs = path.resolve(fromDir, pathPart);
  const repoRel = assertInsideRepo(repoRoot, candidateAbs).replace(/\/+$/, '');

  const pagesBySource = new Map(manifest.pages.map((p) => [p.source, p]));
  const direct = pagesBySource.get(repoRel);
  if (direct) {
    return `${basePrefix}/${direct.slug}/${fragment}`;
  }

  const readmeCandidate = repoRel ? `${repoRel}/README.md` : 'README.md';
  const readmePage = pagesBySource.get(readmeCandidate);
  if (readmePage) {
    return `${basePrefix}/${readmePage.slug}/${fragment}`;
  }

  const indexCandidate = repoRel ? `${repoRel}/index.md` : 'index.md';
  const indexPage = pagesBySource.get(indexCandidate);
  if (indexPage) {
    return `${basePrefix}/${indexPage.slug}/${fragment}`;
  }

  const sourceLinks = manifest.sourceLinks || {};
  if (Object.hasOwn(sourceLinks, repoRel)) {
    const revision = sourceLinks[repoRel];
    return `${sourceBlobUrl(manifest, repoRel, revision === 'current' ? manifest.sourceRevision : revision)}${fragment}`;
  }

  throw new Error(`Unresolved local link "${rawTarget}" in ${fromSource} (resolved to "${repoRel}")`);
}

function escapeHtmlAttr(value) {
  return String(value)
    .replace(/&/g, '&amp;')
    .replace(/"/g, '&quot;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;');
}

function resolveAssetEntry(fromSource, rawTarget, manifest, repoRoot) {
  const decoded = decodeURIComponent(rawTarget);
  const { pathPart } = splitUrlAndFragment(decoded);
  const fromDir = path.dirname(path.resolve(repoRoot, fromSource));
  const candidateAbs = path.resolve(fromDir, pathPart);
  const repoRel = assertInsideRepo(repoRoot, candidateAbs);

  const asset = (manifest.assets || []).find((a) => a.source === repoRel);
  if (!asset) {
    throw new Error(`Unapproved or missing image asset "${rawTarget}" in ${fromSource} (resolved to "${repoRel}")`);
  }
  return asset;
}

function resolveAssetTarget(fromSource, rawTarget, manifest, repoRoot, basePrefix) {
  const asset = resolveAssetEntry(fromSource, rawTarget, manifest, repoRoot);
  return `${basePrefix}/${asset.publicTarget}`;
}

function findInlineUrlSpan(sourceText, node) {
  const start = node.position.start.offset;
  const end = node.position.end.offset;
  const slice = sourceText.slice(start, end);

  let searchFrom = 0;
  if (Array.isArray(node.children) && node.children.length > 0) {
    const lastChild = node.children[node.children.length - 1];
    if (lastChild?.position?.end?.offset != null) {
      searchFrom = Math.max(0, lastChild.position.end.offset - start);
    }
  }
  const parenIndex = slice.indexOf('](', searchFrom);
  if (parenIndex === -1) {
    return null;
  }
  const destStart = parenIndex + 2;
  const tail = slice.slice(destStart);
  const urlMatch = tail.match(/^(\s*)(<([^>]+)>|([^\s)]+))/);
  if (!urlMatch) {
    return null;
  }
  const leadingWs = urlMatch[1];
  const fullToken = urlMatch[2];
  const rawUrl = urlMatch[3] ?? urlMatch[4];
  const tokenStart = start + destStart + leadingWs.length;
  const tokenEnd = tokenStart + fullToken.length;
  return { start: tokenStart, end: tokenEnd, rawUrl, wrapped: Boolean(urlMatch[3]) };
}

function findDefinitionUrlSpan(sourceText, node) {
  const start = node.position.start.offset;
  const end = node.position.end.offset;
  const slice = sourceText.slice(start, end);
  const colonIdx = slice.indexOf(']:');
  if (colonIdx === -1) return null;
  const afterColon = slice.slice(colonIdx + 2);
  const urlMatch = afterColon.match(/^(\s*)(<([^>]+)>|(\S+))/);
  if (!urlMatch) return null;
  const leadingWs = urlMatch[1];
  const fullToken = urlMatch[2];
  const rawUrl = urlMatch[3] ?? urlMatch[4];
  const tokenStart = start + colonIdx + 2 + leadingWs.length;
  const tokenEnd = tokenStart + fullToken.length;
  return { start: tokenStart, end: tokenEnd, rawUrl, wrapped: Boolean(urlMatch[3]) };
}

function rewriteHtmlAttributes(htmlSlice, fromSource, manifest, repoRoot, basePrefix) {
  let updated = htmlSlice.replace(
    /(<img\b[^>]*?\bsrc\s*=\s*)(["'])([^"']+)\2/gi,
    (full, prefix, quote, rawSrc) => {
      if (isExternalOrFragment(rawSrc)) return full;
      const rewritten = resolveAssetTarget(fromSource, rawSrc, manifest, repoRoot, basePrefix);
      return `${prefix}${quote}${rewritten}${quote}`;
    },
  );
  updated = updated.replace(
    /(<a\b[^>]*?\bhref\s*=\s*)(["'])([^"']+)\2/gi,
    (full, prefix, quote, rawHref) => {
      if (isExternalOrFragment(rawHref)) return full;
      const rewritten = resolvePageTarget(fromSource, rawHref, manifest, repoRoot, basePrefix);
      return `${prefix}${quote}${rewritten}${quote}`;
    },
  );
  return updated;
}

function escapeYamlString(value) {
  return JSON.stringify(String(value));
}

export function transformDocument(page, manifest, repoRoot, basePath = '/') {
  const absPath = path.resolve(repoRoot, page.source);
  const rawText = fs.readFileSync(absPath, 'utf8').replace(/\r\n/g, '\n');
  const tree = parser.parse(rawText);
  const basePrefix = normalizeBasePrefix(basePath);

  const edits = [];
  let derivedTitle = page.title;
  let removedFirstH1 = false;

  for (const child of tree.children) {
    if (child.type === 'heading' && child.depth === 1 && !removedFirstH1) {
      const h1Text = extractNodeText(child).trim();
      if (h1Text) {
        derivedTitle = page.title || h1Text;
      }
      const h1Slug = githubSlug(h1Text);
      const start = child.position.start.offset;
      let end = child.position.end.offset;
      while (rawText[end] === '\n') {
        end += 1;
        break;
      }
      // Preserve incoming title anchor silently if anything deep-links to the H1 slug.
      const anchorMarker = h1Slug ? `<span id="${h1Slug}"></span>\n\n` : '';
      edits.push({ start, end, replacement: anchorMarker });
      removedFirstH1 = true;
      break;
    }
  }

  visit(tree, (node) => {
    if (node.type === 'link') {
      if (!node.url || isExternalOrFragment(node.url)) return;
      const span = findInlineUrlSpan(rawText, node);
      if (!span) return;
      const rewritten = resolvePageTarget(page.source, span.rawUrl, manifest, repoRoot, basePrefix);
      edits.push({ start: span.start, end: span.end, replacement: rewritten });
    } else if (node.type === 'image') {
      if (!node.url || isExternalOrFragment(node.url)) return;
      const span = findInlineUrlSpan(rawText, node);
      if (!span) return;
      const asset = resolveAssetEntry(page.source, span.rawUrl, manifest, repoRoot);
      const rewritten = `${basePrefix}/${asset.publicTarget}`;
      if (asset.source.startsWith('docs/screenshots/')) {
        const alt = escapeHtmlAttr(node.alt || '');
        const replacement = `<a class="rc-screenshot-link" href="${rewritten}" target="_blank" rel="noopener"><img src="${rewritten}" alt="${alt}" loading="lazy" /><span class="rc-screenshot-hint">Open full-size screenshot</span></a>`;
        edits.push({ start: node.position.start.offset, end: node.position.end.offset, replacement });
      } else {
        edits.push({ start: span.start, end: span.end, replacement: rewritten });
      }
    } else if (node.type === 'definition') {
      if (!node.url || isExternalOrFragment(node.url)) return;
      const span = findDefinitionUrlSpan(rawText, node);
      if (!span) return;
      const rewritten = resolvePageTarget(page.source, span.rawUrl, manifest, repoRoot, basePrefix);
      edits.push({ start: span.start, end: span.end, replacement: rewritten });
    } else if (node.type === 'html') {
      const start = node.position.start.offset;
      const end = node.position.end.offset;
      const slice = rawText.slice(start, end);
      const rewritten = rewriteHtmlAttributes(slice, page.source, manifest, repoRoot, basePrefix);
      if (rewritten !== slice) {
        edits.push({ start, end, replacement: rewritten });
      }
    }
  });

  // Sort edits right-to-left and assert no overlapping spans.
  edits.sort((a, b) => b.start - a.start || b.end - a.end);
  for (let i = 1; i < edits.length; i += 1) {
    if (edits[i].end > edits[i - 1].start) {
      throw new Error(`Overlapping Markdown edits in ${page.source}`);
    }
  }

  let body = rawText;
  for (const edit of edits) {
    body = body.slice(0, edit.start) + edit.replacement + body.slice(edit.end);
  }
  body = body.replace(/^\n+/, '');

  const editUrl =
    manifest.repository && manifest.sourceRevision
      ? sourceBlobUrl(manifest, page.source)
      : null;

  const frontmatterLines = [
    '---',
    `title: ${escapeYamlString(derivedTitle)}`,
    `pagefind: ${page.search === false ? 'false' : 'true'}`,
  ];
  if (editUrl) {
    frontmatterLines.push(`editUrl: ${escapeYamlString(editUrl)}`);
  }
  frontmatterLines.push('---', '');

  return `${frontmatterLines.join('\n')}${body.endsWith('\n') ? body : `${body}\n`}`;
}

export function hashSourceFiles(manifest, repoRoot) {
  const hashes = new Map();
  const files = new Set([
    ...manifest.pages.map((p) => p.source),
    ...(manifest.assets || []).map((a) => a.source),
  ]);
  for (const rel of [...files].sort()) {
    const abs = path.resolve(repoRoot, rel);
    const digest = crypto.createHash('sha256').update(fs.readFileSync(abs)).digest('hex');
    hashes.set(rel, digest);
  }
  return hashes;
}

export function outputPathForPage(page, outDocsDir) {
  const baseName = path.basename(page.source).toLowerCase();
  if (baseName === 'readme.md' || baseName === 'index.md') {
    return path.join(outDocsDir, page.slug, 'index.md');
  }
  return path.join(outDocsDir, `${page.slug}.md`);
}

export function generateSiteDocs({
  repoRoot,
  manifest,
  outDocsDir,
  outAssetsDir,
  basePath = '/',
}) {
  validateManifest(manifest, repoRoot);
  const beforeHashes = hashSourceFiles(manifest, repoRoot);

  const generatedDocsRoot = path.join(outDocsDir, 'docs');
  fs.rmSync(generatedDocsRoot, { recursive: true, force: true });
  fs.mkdirSync(generatedDocsRoot, { recursive: true });

  fs.rmSync(outAssetsDir, { recursive: true, force: true });
  fs.mkdirSync(outAssetsDir, { recursive: true });

  const websitePublicDir = path.dirname(outAssetsDir);
  for (const asset of manifest.assets || []) {
    const srcAbs = path.resolve(repoRoot, asset.source);
    const destAbs = path.resolve(websitePublicDir, asset.publicTarget);
    fs.mkdirSync(path.dirname(destAbs), { recursive: true });
    fs.copyFileSync(srcAbs, destAbs);
  }

  for (const page of manifest.pages) {
    const content = transformDocument(page, manifest, repoRoot, basePath);
    const destAbs = outputPathForPage(page, outDocsDir);
    fs.mkdirSync(path.dirname(destAbs), { recursive: true });
    fs.writeFileSync(destAbs, content, 'utf8');
  }

  const afterHashes = hashSourceFiles(manifest, repoRoot);
  for (const [rel, beforeDigest] of beforeHashes.entries()) {
    if (afterHashes.get(rel) !== beforeDigest) {
      throw new Error(`Canonical source file was modified during generation: ${rel}`);
    }
  }

  return {
    pagesCount: manifest.pages.length,
    assetsCount: (manifest.assets || []).length,
  };
}
