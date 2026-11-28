import type { APIRoute, GetStaticPaths } from 'astro';
import { siteManifest, withBase } from '../lib/site-meta';

interface LegacyPageProps {
  slug: string;
}

// Preserve entry links from the v0.4.0 Jekyll documentation as flat HTML files on Pages.
export const getStaticPaths = (() =>
  Object.entries(siteManifest.legacyDocs).map(([legacy, slug]) => ({
    params: { legacy },
    props: { slug },
  }))) satisfies GetStaticPaths;

export const GET: APIRoute<LegacyPageProps> = ({ props, site, url }) => {
  const destination = withBase(`/${props.slug}/`);
  const canonical = new URL(destination, site ?? url);

  return new Response(`<!doctype html>
<html lang="en">
  <head>
    <meta charset="utf-8">
    <meta name="viewport" content="width=device-width, initial-scale=1">
    <title>Documentation moved - RidgeCast</title>
    <link rel="canonical" href="${canonical.href}">
    <meta http-equiv="refresh" content="0;url=${destination}">
  </head>
  <body>
    <h1>Documentation moved</h1>
    <p><a href="${destination}">Open the current documentation page</a>.</p>
    <script>
      if (location.hash) {
        location.replace(document.querySelector('a').href + location.hash);
      }
    </script>
  </body>
</html>`, { headers: { 'Content-Type': 'text/html; charset=utf-8' } });
};
