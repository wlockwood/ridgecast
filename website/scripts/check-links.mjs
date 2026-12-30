import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { parse } from 'node-html-parser';
import { normalizeBasePrefix } from './lib/doc-transform.mjs';
import { resolveSiteEnv } from './lib/site-defaults.mjs';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const websiteRoot = path.resolve(__dirname, '..');
const distDir = path.join(websiteRoot, 'dist');
const manifest = JSON.parse(fs.readFileSync(path.join(websiteRoot, 'content-manifest.json'), 'utf8'));
const { base } = resolveSiteEnv();
const basePrefix = normalizeBasePrefix(base);

if (!fs.existsSync(distDir)) {
  console.error(`Missing build output at ${distDir}`);
  process.exit(1);
}

function walkHtml(dir) {
  const out = [];
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) {
      out.push(...walkHtml(full));
    } else if (entry.isFile() && entry.name.endsWith('.html')) {
      out.push(full);
    }
  }
  return out;
}

const htmlFiles = walkHtml(distDir);
const idsByRoute = new Map();
const parsedPages = new Map();

function distRelToRoute(relPosix) {
  if (relPosix === 'index.html') return '/';
  if (relPosix.endsWith('/index.html')) {
    return `/${relPosix.slice(0, -'index.html'.length)}`;
  }
  return `/${relPosix}`;
}

for (const file of htmlFiles) {
  const relPosix = path.relative(distDir, file).replace(/\\/g, '/');
  const route = distRelToRoute(relPosix);
  const html = fs.readFileSync(file, 'utf8');
  const root = parse(html);
  const ids = new Set();
  for (const el of root.querySelectorAll('[id]')) {
    const id = el.getAttribute('id');
    if (id) ids.add(id);
  }
  idsByRoute.set(route, ids);
  parsedPages.set(file, { route, root });
}

function resolveDistFile(rawHref, currentRoute) {
  const hashIdx = rawHref.indexOf('#');
  const urlPath = hashIdx === -1 ? rawHref : rawHref.slice(0, hashIdx);
  const fragment = hashIdx === -1 ? '' : rawHref.slice(hashIdx + 1);

  let pathname = urlPath;
  if (pathname.startsWith('/')) {
    if (basePrefix && pathname === basePrefix) {
      pathname = '/';
    } else if (basePrefix && pathname.startsWith(`${basePrefix}/`)) {
      pathname = pathname.slice(basePrefix.length);
    } else if (basePrefix) {
      return { missingBasePrefix: true, pathname, fragment };
    }
  } else if (pathname === '') {
    pathname = currentRoute;
  } else {
    const currentDir = currentRoute.endsWith('/') ? currentRoute : path.posix.dirname(currentRoute);
    pathname = path.posix.resolve(currentDir, pathname);
  }

  const trimmed = pathname.replace(/^\/+|\/+$/g, '');
  const candidates = [];
  if (!trimmed) {
    candidates.push(path.join(distDir, 'index.html'));
  } else {
    candidates.push(path.join(distDir, trimmed));
    candidates.push(path.join(distDir, trimmed, 'index.html'));
    candidates.push(path.join(distDir, `${trimmed}.html`));
  }

  const found = candidates.find((c) => fs.existsSync(c) && fs.statSync(c).isFile());
  if (!found) {
    return { missing: true, pathname, fragment };
  }
  const foundRel = path.relative(distDir, found).replace(/\\/g, '/');
  return { found, route: distRelToRoute(foundRel), fragment };
}

const failures = [];

for (const [file, { route, root }] of parsedPages.entries()) {
  const relFile = path.relative(distDir, file).replace(/\\/g, '/');

  for (const anchor of root.querySelectorAll('a[href]')) {
    const href = (anchor.getAttribute('href') || '').trim();
    if (!href || /^(https?:\/\/|mailto:|tel:|javascript:|data:)/i.test(href)) {
      continue;
    }
    const res = resolveDistFile(href, route);
    if (res.missingBasePrefix) {
      failures.push(`${relFile}: internal link "${href}" is missing base prefix "${basePrefix}"`);
      continue;
    }
    if (res.missing) {
      failures.push(`${relFile}: broken internal link "${href}"`);
      continue;
    }
    if (res.fragment) {
      const targetIds = idsByRoute.get(res.route);
      if (!targetIds || !targetIds.has(decodeURIComponent(res.fragment))) {
        failures.push(`${relFile}: broken fragment "#${res.fragment}" on "${href}" (route ${res.route})`);
      }
    }
  }

  for (const img of root.querySelectorAll('img[src]')) {
    const src = (img.getAttribute('src') || '').trim();
    if (!src || /^(https?:\/\/|data:)/i.test(src)) continue;
    const res = resolveDistFile(src, route);
    if (res.missingBasePrefix) {
      failures.push(`${relFile}: image src "${src}" is missing base prefix "${basePrefix}"`);
    } else if (res.missing) {
      failures.push(`${relFile}: missing image asset "${src}"`);
    }
  }
}

// Verify every approved tour screenshot and glossary page exists in dist.
for (const asset of manifest.assets || []) {
  const expectedAsset = path.join(distDir, asset.publicTarget);
  if (!fs.existsSync(expectedAsset)) {
    failures.push(`Built dist missing approved asset: ${asset.publicTarget}`);
  }
}

const glossaryIds = idsByRoute.get('/docs/glossary/');
if (!glossaryIds || !glossaryIds.has('ridgecast-specific-terms')) {
  failures.push('Built /docs/glossary/ missing expected #ridgecast-specific-terms heading ID');
}

const docsIndex = parsedPages.get(path.join(distDir, 'docs', 'index.html'))?.root;
const sidebarLinks = new Set(docsIndex?.querySelectorAll('nav[aria-label="Main"] a[href]')
  .map((anchor) => anchor.getAttribute('href')));

for (const page of manifest.pages) {
  if (!sidebarLinks.has(`${basePrefix}/${page.slug}/`)) {
    failures.push(`Documentation sidebar missing page: ${page.slug}`);
  }

  const expectedHtml = path.join(distDir, page.slug, 'index.html');
  const builtPage = parsedPages.get(expectedHtml);
  if (!builtPage) {
    failures.push(`Missing built documentation page: ${page.slug}`);
    continue;
  }
  if (page.search === false && builtPage.root.querySelector('[data-pagefind-body]')) {
    failures.push(`Developer page ${page.slug} should be excluded from Pagefind indexing`);
  }
}

if (failures.length > 0) {
  for (const f of failures) {
    console.error(`LINK CHECK ERROR: ${f}`);
  }
  process.exit(1);
}

console.log(`Checked ${htmlFiles.length} built HTML files: all internal links, assets, and fragments resolved.`);
