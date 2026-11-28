import manifest from '../../content-manifest.json';
import { resolveSourceRevision } from '../../scripts/lib/site-defaults.mjs';

const sourceRevision = resolveSourceRevision(manifest.sourceRevision);
export const siteManifest = {
  ...manifest,
  sourceRevision,
  sourceRevisionShort: sourceRevision.slice(0, 8),
};

export function withBase(routePath: string): string {
  const base = import.meta.env.BASE_URL || '/';
  const cleanBase = base.endsWith('/') ? base.slice(0, -1) : base;
  const cleanPath = routePath.startsWith('/') ? routePath : `/${routePath}`;
  if (!cleanBase) return cleanPath;
  return `${cleanBase}${cleanPath}`;
}

export function sourceBlobUrl(repoRelativePath: string): string {
  return `https://github.com/${manifest.repository}/blob/${sourceRevision}/${repoRelativePath}`;
}
