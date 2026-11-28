export const DEFAULT_SITE = 'https://wlockwood.github.io';
export const DEFAULT_BASE = '/ridgecast';

export function resolveSourceRevision(fallback, env = process.env) {
  return /^[0-9a-f]{40}$/.test(env.GITHUB_SHA ?? '') ? env.GITHUB_SHA : fallback;
}

export function resolveSiteEnv(env = process.env) {
  return {
    site: env.ASTRO_SITE ?? DEFAULT_SITE,
    base: env.ASTRO_BASE ?? DEFAULT_BASE,
  };
}
