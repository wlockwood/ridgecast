import fs from 'node:fs';
import { defineConfig } from 'astro/config';
import starlight from '@astrojs/starlight';
import { resolveSiteEnv, resolveSourceRevision } from './scripts/lib/site-defaults.mjs';

const manifest = JSON.parse(fs.readFileSync(new URL('./content-manifest.json', import.meta.url), 'utf8'));
const sourceRevision = resolveSourceRevision(manifest.sourceRevision);
const { site, base } = resolveSiteEnv();

export default defineConfig({
  site,
  base,
  trailingSlash: 'always',
  integrations: [
    starlight({
      title: 'RidgeCast',
      description:
        'Desktop radio and mesh network planning with terrain-aware propagation, clutter, coverage maps, and resilience analysis.',
      favicon: '/favicon.ico',
      disable404Route: true,
      logo: {
        light: './src/assets/branding/logo-light.svg',
        dark: './src/assets/branding/logo-dark.svg',
        alt: 'RidgeCast network mark',
      },
      customCss: ['./src/styles/site.css'],
      components: {
        Header: './src/components/StarlightHeader.astro',
        Footer: './src/components/StarlightFooter.astro',
      },
      social: [
        {
          icon: 'github',
          label: 'GitHub',
          href: 'https://github.com/wlockwood/ridgecast',
        },
      ],
      editLink: {
        baseUrl: `https://github.com/${manifest.repository}/blob/${sourceRevision}/`,
      },
      sidebar: [
        {
          label: 'Site',
          items: [
            { label: 'Home', link: '/' },
            { label: 'Install & Downloads', link: '/download/' },
            { label: 'Examples', link: '/examples/' },
            { label: 'Video Guides', link: '/videos/' },
            { label: 'Documentation index', slug: 'docs' },
          ],
        },
        {
          label: 'Start here',
          items: [
            { label: 'Install and run RidgeCast', slug: 'docs/how-to/install-and-run' },
            { label: 'Visual tour', slug: 'docs/visual-tour' },
            { label: 'Plan your first network', slug: 'docs/tutorials/plan-your-first-network' },
            { label: 'Explore the offline starters', slug: 'docs/tutorials/offline-starters' },
            { label: 'Interface modes', link: '/docs/reference/controls-and-shortcuts/#interface-mode-basic-advanced-and-experimental' },
            { label: 'Use the in-app companion guides', slug: 'docs/how-to/use-companion-guides' },
          ],
        },
        {
          label: 'Complete a task',
          items: [
            {
              label: 'Build and edit networks',
              collapsed: true,
              items: [
                { label: 'Create and configure a network', slug: 'docs/how-to/create-and-configure-a-network' },
                { label: 'Navigate and edit on the map', slug: 'docs/how-to/navigate-and-edit-on-the-map' },
                { label: 'Configure network nodes', slug: 'docs/how-to/configure-network-nodes' },
                { label: 'Import a Radio Mobile network', slug: 'docs/how-to/import-radio-mobile-network' },
              ],
            },
            {
              label: 'Check links and coverage',
              collapsed: true,
              items: [
                { label: 'Evaluate a radio link', slug: 'docs/how-to/evaluate-a-radio-link' },
                { label: 'Inspect a viewshed and 360° horizon', slug: 'docs/how-to/inspect-a-viewshed' },
                { label: 'Generate and export a coverage map', slug: 'docs/how-to/generate-and-export-coverage' },
                { label: 'Create a node coverage report', slug: 'docs/how-to/create-coverage-reports' },
              ],
            },
            {
              label: 'Find sites and test the network',
              collapsed: true,
              items: [
                { label: 'Find and validate a candidate site', slug: 'docs/how-to/find-and-validate-a-site' },
                { label: 'Optimize a network of sites', slug: 'docs/how-to/optimize-network-sites' },
                { label: 'Run RidgeCast from Python', slug: 'docs/how-to/python-planning' },
                { label: 'Propose a repeater chain', slug: 'docs/how-to/plan-a-repeater-chain' },
                { label: 'Coordinate repeaters', slug: 'docs/how-to/coordinate-repeaters' },
                { label: 'Analyze network resilience', slug: 'docs/how-to/analyze-network-resilience' },
                { label: 'Compare Waev observations (beta)', slug: 'docs/how-to/compare-waev-observations' },
                { label: 'Compare a drive test with the model', slug: 'docs/how-to/compare-field-logs' },
                { label: 'Test a receiver adjustment', slug: 'docs/how-to/validate-field-observations' },
                { label: 'Estimate packet delivery', slug: 'docs/how-to/analyze-packet-delivery' },
              ],
            },
            {
              label: 'Manage data and files',
              collapsed: true,
              items: [
                { label: 'Work offline and manage cached data', slug: 'docs/how-to/work-offline-and-manage-caches' },
                { label: 'Register local terrain, surveys and land cover', slug: 'docs/how-to/register-local-raster-sources' },
                { label: 'Use FCC amateur-license data', slug: 'docs/how-to/use-fcc-amateur-data' },
                { label: 'Import vector overlays and export GIS data', slug: 'docs/how-to/import-overlays-and-export-gis' },
                { label: 'Share an interactive map', slug: 'docs/how-to/share-an-interactive-map' },
                { label: 'Share an online network', slug: 'docs/how-to/share-an-online-network' },
                { label: 'Host an online network on Cloudflare', slug: 'docs/how-to/host-an-online-network' },
                { label: 'Publish a WorldPop mirror', slug: 'docs/how-to/publish-a-worldpop-mirror' },
              ],
            },
            {
              label: 'Configure and troubleshoot',
              collapsed: true,
              items: [
                { label: 'Troubleshoot RidgeCast', slug: 'docs/how-to/troubleshoot' },
                { label: 'Benchmark this computer', slug: 'docs/how-to/benchmark-this-computer' },
                { label: 'Drive RidgeCast from an AI assistant', slug: 'docs/how-to/drive-ridgecast-from-an-ai-assistant' },
              ],
            },
          ],
        },
        {
          label: 'Reference',
          collapsed: true,
          items: [
            { label: 'Glossary', slug: 'docs/glossary' },
            { label: 'Model limitations', slug: 'docs/reference/model-limitations' },
            { label: 'Data, caches, mirrors & offline', slug: 'docs/data-and-caching' },
            { label: 'Data sources and caches', slug: 'docs/reference/data-sources-and-caches' },
            { label: 'Regional land-cover sources', slug: 'docs/reference/regional-land-cover-sources' },
            { label: 'Controls and shortcuts', slug: 'docs/reference/controls-and-shortcuts' },
            { label: 'Display units', slug: 'docs/reference/display-units' },
            { label: 'Nodes and systems', slug: 'docs/reference/nodes-and-systems' },
            { label: 'Radio checks and LoRa packet timing', slug: 'docs/reference/radio-checks' },
            { label: 'Map views', slug: 'docs/reference/map-views' },
            { label: 'Link View Settings', slug: 'docs/reference/link-view-settings' },
            { label: 'Connectivity priorities', slug: 'docs/concepts/connectivity-priorities' },
            { label: 'Partial link result cache', slug: 'docs/concepts/link-result-cache' },
            { label: 'Shortnames', slug: 'docs/reference/shortnames' },
            { label: 'Propagation settings', slug: 'docs/reference/propagation-settings' },
            { label: 'Optional scientific CPU models', slug: 'docs/reference/scientific-models' },
            { label: 'Co-channel interference scenarios', slug: 'docs/reference/interference-scenarios' },
            { label: 'Coverage modes', slug: 'docs/reference/coverage-modes' },
            { label: 'Traffic Simulation evidence and scorecard', slug: 'docs/reference/packet-simulation' },
            { label: 'Network-analysis commands', slug: 'docs/reference/network-analysis' },
            { label: 'Command-line planning', slug: 'docs/reference/command-line' },
            { label: 'Files and interchange formats', slug: 'docs/reference/files-and-formats' },
            { label: 'Import formats and limits', slug: 'docs/reference/import-formats' },
            { label: 'Editable LiDAR source catalog', slug: 'docs/reference/lidar-source-catalog' },
            { label: 'Terrain blocks, circles & profiles', slug: 'docs/reference/terrain-subtile-access' },
            { label: 'Water sources and mask provenance', slug: 'docs/reference/water-mask-provenance' },
            { label: 'Performance & measured differences', slug: 'docs/reference/performance' },
            { label: 'Mixed CPU & GPU benchmark', slug: 'docs/reference/mixed-device-benchmark' },
            { label: 'Mixed-device qualification', slug: 'docs/reference/mixed-device-qualification' },
            { label: 'Fast Site Finder benchmark', slug: 'docs/reference/site-finder-fast-benchmark' },
            { label: 'MCP server', slug: 'docs/reference/mcp-server' },
            { label: 'Direct dependencies', slug: 'docs/reference/dependencies' },
          ],
        },
        {
          label: 'Understand the models',
          collapsed: true,
          items: [
            { label: 'Concepts overview', slug: 'docs/concepts' },
            { label: 'Choosing a propagation model', slug: 'docs/concepts/propagation-models' },
            { label: 'Clutter, LiDAR, and canopy density', slug: 'docs/concepts/clutter-and-lidar' },
            { label: 'From transmit power to fade margin', slug: 'docs/concepts/link-budget-and-noise' },
            { label: 'Coverage maps', slug: 'docs/concepts/coverage' },
            { label: 'How site portfolios are compared', slug: 'docs/concepts/site-portfolios' },
            { label: 'Finding sites', slug: 'docs/concepts/site-finder' },
            { label: 'Network analysis', slug: 'docs/concepts/network-analysis' },
          ],
        },
        {
          label: 'Project & Developer',
          collapsed: true,
          items: [
            { label: 'RidgeCast 0.6.0 release notes', slug: 'docs/project/release-0-6-0' },
            { label: 'RidgeCast 0.5.0 release notes', slug: 'docs/project/release-0-5-0' },
            { label: 'RidgeCast 0.4.0 release notes', slug: 'docs/project/release-0-4-0' },
            { label: 'Security policy', slug: 'docs/project/security' },
            { label: 'Third-party notices', slug: 'docs/project/third-party-notices' },
            { label: 'Propagation model decisions (Dev)', slug: 'docs/project/propagation-model-decisions' },
            { label: 'Application concurrency (Dev)', slug: 'docs/project/app-concurrency' },
            { label: 'Contributing (Dev)', slug: 'docs/project/contributing' },
            { label: 'Threat model (Dev)', slug: 'docs/project/threat-model' },
            { label: 'Collaborative review protocol (Dev)', slug: 'docs/project/review-protocol' },
            { label: 'Screenshot checklist (Dev)', slug: 'docs/project/screenshots-checklist' },
          ],
        },
      ],
    }),
  ],
});
