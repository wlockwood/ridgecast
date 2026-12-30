# RidgeCast Website

Documentation and installation website for RidgeCast, built with Astro and Starlight. The default GitHub Pages URL is `https://wlockwood.github.io/ridgecast/` and the intended custom domain is `https://ridgecast.org`.

## Architecture & file layout

- **Website-only pages (`website/src/pages/`):** Hand-authored Astro pages for Overview (`index.astro`), Install (`download.astro`, reading `website/src/data/downloads.json`), Examples (`examples.astro`), and `404.astro`, sharing `website/src/layouts/MarketingLayout.astro` and `website/src/styles/site.css`.
- **Canonical docs stay authoritative (`docs/`):** Application Markdown in `docs/`, `CONTRIBUTING.md`, `SECURITY.md`, and `THIRD_PARTY_NOTICES.md` is never edited for website formatting. Instead, `npm run prepare:docs` reads `website/content-manifest.json` as an **allowlist**, rewrites local relative links and image paths using syntax-aware AST parsing, and generates temporary Starlight pages under `website/src/content/docs/docs/` and approved images under `website/public/generated-doc-assets/`.
- **Generated directories are Git-ignored:** Never hand-edit or commit files inside `website/src/content/docs/docs/`, `website/public/generated-doc-assets/`, or `website/dist/`.
- **Old documentation entry URLs:** `legacyDocs` in the manifest maps four v0.4.0 Markdown-era entry paths to current documentation routes. Keep those mappings current when changing a destination slug.
- **Publication coverage:** Every Markdown file in `docs/` needs a `pages` entry or an explicit match in `excludedPatterns`. The allowlist and transformer also reject runtime geodata, FCC ULS amateur records, caches, and excluded internal docs.
- **Developer pages & search:** The manifest controls search per page. `"search": false` sets `pagefind: false` so internal engineering and contributor material stays out of ordinary site search. Release notes, the security policy, and third-party notices remain searchable.

## Local commands

Run all commands from `website/` using Node `26.13.1` (pinned in `website/.node-version` for `fnm`/`nvm`/CI):

```bash
npm ci
npx playwright install chromium   # Required once before test:smoke (unless using local Chrome below)
npm run prepare:docs
npm run check:content
npm run test:content
npm run check
npm run build
npm run check:links
npm run test:smoke
npm run dev
```

What each script does (note that `check:links` and `test:smoke` inspect `website/dist`, so run `npm run build` first):
- `npm run prepare:docs` - cleans and regenerates `website/src/content/docs/docs/` and `website/public/generated-doc-assets/` from canonical Markdown.
- `npm run check:content` - verifies the generated pages and images match the current canonical sources, using the same base path and source revision as `prepare:docs`.
- `npm run test:content` - runs Node unit tests (`tests/prepare-docs.test.mjs`) for link rewriting, asset allowlist, exclusions, and determinism.
- `npm run check` - runs `prepare:docs`, `check:content`, and `astro check` (TypeScript/Astro diagnostics).
- `npm run build` - runs `prepare:docs`, `check:content`, and `astro build` into `website/dist`.
- `npm run check:links` - validates internal links, images, and heading fragments in `website/dist`, and checks that every manifest page was built and is linked in the documentation sidebar.
- `npm run test:smoke` - runs Playwright browser tests (`tests/site.spec.ts`) against `astro preview` (`http://127.0.0.1:4321`).
- `npm run dev` - runs `prepare:docs` once at startup and serves `http://localhost:4321` (re-run `npm run prepare:docs` in another terminal if you edit files under `docs/`).

On Windows, to point Playwright at an already-installed Chrome instead of downloading Chromium, set `PLAYWRIGHT_CHROME_PATH`:

```powershell
$env:PLAYWRIGHT_CHROME_PATH = "C:\Program Files\Google\Chrome\Application\chrome.exe"
npm run test:smoke
```

## Updating content, manifest, and releases

1. **Application docs:** Edit the canonical Markdown in `docs/`. Write standard relative Markdown links and image paths as usual; if you add a new doc page or screenshot, register it in `website/content-manifest.json` (`pages` requires `source`, `slug` starting with `docs/` without leading/trailing slashes, `title`, `section`, and `search`; `assets` maps `source` to `publicTarget` under `generated-doc-assets/`) and add its `slug` to the `sidebar` (`{ label, slug }`) in `website/astro.config.mjs`. Run `pwsh -File tools/check-doc-links.ps1` (requires PowerShell 7) from the repository root, then run `npm run test:content`, `npm run check`, `npm run build`, `npm run check:links`, and `npm run test:smoke` inside `website/`.
2. **Source-file links.** Add repository files linked from canonical pages to the `sourceLinks` allowlist. Use `"current"` for links that follow the page's build revision and an explicit full commit SHA for intentionally historical material. On GitHub the build uses its commit SHA. Local builds use the manifest's `sourceRevision` fallback.
3. **Overview, Install, and Examples.** When a workflow, mode, or prerequisite changes, check the summaries in `website/src/pages/`. Keep detailed procedures in the canonical Markdown and link to them from those pages.
4. **New application release.** Prepare the documentation snapshot and versioned release notes before tagging the checked-in source. Follow [Release pipeline v2](#release-pipeline-v2) for the standard stable Windows release or the [signed or manual release procedure](../packaging/README.md#signed-or-manual-release) when publishing locally.

## Video guides and YouTube descriptions

The video series lives at `/videos/`. Each guide has an `index.md` in its own episode folder under `src/pages/videos/`. Set `youtubeUrl` near the top of that Markdown file to the video’s YouTube URL when it’s ready. The page will replace “YouTube link coming soon” with a watch link.

The matching folder under `public/videos/` contains the cover and the episode’s downloadable practice files, captions, and any browser-ready examples. Keep the episode folder name stable because the corresponding plain-text file in `youtube-descriptions/` links to that address. Paste the entire text file into the YouTube description box after the site deploys.

## Publishing & custom-domain cutover

- **Workflow & triggers:** `.github/workflows/website.yml` verifies changes to the site, its inputs, and its link checker on pull requests and pushes to `main`. It builds and runs browser tests for both the root-domain layout and the configured deployment layout. Pushes and manual runs on `main` deploy `website/dist` to GitHub Pages after the checks pass. For a docs update that should be live, confirm the Pages deployment succeeded and match the revision in the site's footer against the workflow commit.
- **First deployment.** If public `main` still contains the documentation-only checkout, follow the [one-time source transition](../packaging/README.md#one-time-transition-from-the-documentation-only-repository) to publish the reviewed source and workflow. In repository **Settings → Pages**, set **Build and deployment → Source** to **GitHub Actions**. Use the existing **Website** workflow. Once Pages is configured, open **Actions → Website → Run workflow**, select `main`, and verify the first deployment at `https://wlockwood.github.io/ridgecast/`. The Install page will show the current stable GitHub Release until a newer stable release is published and the site rebuilds. See [GitHub’s publishing source instructions](https://docs.github.com/en/pages/getting-started-with-github-pages/configuring-a-publishing-source-for-your-github-pages-site).
- **Site URL and base path.** The site URL is the origin, such as `https://wlockwood.github.io`, and the base path is the path prefix, such as `/ridgecast`. The workflow supplies its own defaults for both and reads `WEBSITE_SITE` and `WEBSITE_BASE` from **Settings → Secrets and variables → Actions → Variables**. Local builds use `website/scripts/lib/site-defaults.mjs` unless `ASTRO_SITE` and `ASTRO_BASE` are set in the shell.
- **Testing root-domain build locally:**
  - Bash: `ASTRO_SITE=https://ridgecast.org ASTRO_BASE=/ npm run build && ASTRO_SITE=https://ridgecast.org ASTRO_BASE=/ npm run check:links && ASTRO_SITE=https://ridgecast.org ASTRO_BASE=/ npm run test:smoke`
  - PowerShell: `$env:ASTRO_SITE = "https://ridgecast.org"; $env:ASTRO_BASE = "/"; npm run build; npm run check:links; npm run test:smoke`
- **Custom domain (`https://ridgecast.org`) cutover:**
  1. Verify `ridgecast.org` under your personal GitHub **Settings → Pages → Add a domain** (TXT record in Cloudflare).
  2. In repository **Settings → Pages**, set **Custom domain** to `ridgecast.org`.
  3. In Cloudflare DNS for `ridgecast.org`, update only the apex `@` A records (`185.199.108.153`, `185.199.109.153`, `185.199.110.153`, `185.199.111.153`) and `www` CNAME (`wlockwood.github.io`) as **DNS only** (gray cloud). **Do not modify or remove `worldpop.ridgecast.org`** or its Cloudflare R2 bucket/custom domain.
  4. Set repository Actions variables `WEBSITE_SITE` to `https://ridgecast.org` and `WEBSITE_BASE` to `/`, then run **Website** on `main`. For local testing at the same URL, use the `ASTRO_SITE` and `ASTRO_BASE` overrides above.
  5. Enable **Enforce HTTPS** in repository **Settings → Pages** once available. Verify that `https://ridgecast.org` serves the site, that `https://www.ridgecast.org` redirects there, and that a `HEAD` request against a known hosted raster on `worldpop.ridgecast.org` succeeds. See [GitHub’s custom domain instructions](https://docs.github.com/en/pages/configuring-a-custom-domain-for-your-github-pages-site/managing-a-custom-domain-for-your-github-pages-site).

## Rollback

To roll back a bad website deployment, revert the offending commit(s) (under `website/`, `.github/workflows/website.yml`, or `docs/` if a documentation edit broke generation) via a new commit or revert PR on `main` so `.github/workflows/website.yml` redeploys the reverted state. (Triggering `workflow_dispatch` manually only re-runs the current branch state; it does not revert a broken commit.) Never alter Cloudflare DNS or R2 storage for `worldpop.ridgecast.org` during a website rollback.


## Release pipeline v2

Include `docs/releases/X.Y.Z.md`, its canonical index and website entries, and
the snapshot metadata in the source reviewed for the tag. Set `channel`,
`versionLabel`, and `verifiedReleaseTag` in `website/content-manifest.json` for
that snapshot. Set `releaseNotesSlug` and `snapshot.releaseNotesTitle` in
`website/src/data/downloads.json` to the matching notes. The workflow reads the
versioned notes from the tagged source and builds the website from `main` after
the binary assets are published.

Commit the reviewed source and version changes, then run
`packaging/Release-RidgeCast.ps1 -Tag vX.Y.Z -Title "Terrain and Network Planning"`.
It prepares a separate public snapshot using only the committed source files.
For each release, review the important changes and provide a nonempty title;
GitHub displays it alongside the tag.
The title is supplied by the release operator, not generated by the workflow.
The local command verifies the candidate before pushing `main` and a new tag
to `wlockwood/ridgecast`. It then dispatches Release v2 for that exact commit.
`-CheckOnly` runs the local checks without pushing or dispatching. Once the
push succeeds, a later Actions failure can leave the tag in place. Inspect
Actions and the existing release before recovery.

Release v2 builds on Windows and publishes the desktop and MCP executables,
portable ZIP, installer, checksums, and offline documentation. It uses the
committed versioned notes and dispatches the Website workflow after publishing.
The release build is unsigned. Use the [signed or manual release procedure](../packaging/README.md#signed-or-manual-release)
when publishing a signed update. Check both workflow runs. After Pages deploys,
open the Install page and verify the stable release link, documentation snapshot
label, and release notes. Match the site footer revision to the Website run's
commit.
If dispatch fails after publication, run the Website workflow manually on `main`.
If draft creation or publication fails, inspect the release and retained workflow
artifact rather than blindly rerunning a publishing step.

The Website workflow fetches GitHub's latest stable release at build time and
shows its version and release link on the install page. This is separate from
the documentation snapshot label and does not rewrite tracked metadata. Pull
request and local builds work without release metadata. Deployed builds require a
reachable stable GitHub Release; an API error fails the build instead of silently
publishing stale release information. The site workflow must already exist on
`main`, GitHub Pages must use Actions, and the invoking account needs push and
workflow-dispatch access. The release workflow requires an explicit dispatch.
