import { test, expect } from '@playwright/test';
import { latestRelease } from '../scripts/lib/latest-release.mjs';
import { resolveSiteEnv } from '../scripts/lib/site-defaults.mjs';
import downloads from '../src/data/downloads.json' with { type: 'json' };
import manifest from '../content-manifest.json' with { type: 'json' };

const { base: rawBase } = resolveSiteEnv();
const basePrefix = rawBase === '/' ? '' : `/${rawBase.replace(/^\/+|\/+$/g, '')}`;
const url = (p: string) => `${basePrefix}${p}`;

test('homepage shows the I-5 map example and works at 1440px and 375px', async ({ page }) => {
  await page.setViewportSize({ width: 1440, height: 900 });
  await page.goto(url('/'));

  await expect(page).toHaveTitle(/RidgeCast/);
  await expect(page.locator('body')).toContainText(manifest.versionLabel);
  await expect(page.locator('figcaption').first()).toContainText('Basic workspace.');
  await expect(page.locator('figcaption').first()).toContainText('I-5 corridor');
  await expect(page.locator('a', { hasText: 'Install RidgeCast' })).toHaveAttribute('href', url('/download/'));
  await expect(page.locator('a', { hasText: 'Plan your first network' })).toHaveAttribute(
    'href',
    url('/docs/tutorials/plan-your-first-network/'),
  );

  const heroImg = page.locator('figure img').first();
  await expect(heroImg).toBeVisible();
  const loaded = await heroImg.evaluate((img: HTMLImageElement) => img.complete && img.naturalWidth > 0);
  expect(loaded).toBe(true);

  const overflowDesktop = await page.evaluate(
    () => document.documentElement.scrollWidth > document.documentElement.clientWidth,
  );
  expect(overflowDesktop).toBe(false);

  // Mobile layout and menu toggle around 375px
  await page.setViewportSize({ width: 375, height: 812 });
  const menuBtn = page.locator('#rc-menu-toggle');
  await expect(menuBtn).toBeVisible();
  await menuBtn.click();
  await expect(page.locator('#rc-mobile-menu')).toBeVisible();

  const overflowMobile = await page.evaluate(
    () => document.documentElement.scrollWidth > document.documentElement.clientWidth,
  );
  expect(overflowMobile).toBe(false);
});

test('the homepage leads to platform choices and a Basic coverage example', async ({ page }) => {
  await page.goto(url('/'));
  const main = page.getByRole('main');
  await main.getByRole('link', { name: 'Install RidgeCast', exact: true }).click();
  await expect(page).toHaveURL(url('/download/'));
  await main.getByRole('link', { name: 'Windows installer or ZIP', exact: true }).click();
  await expect(page).toHaveURL(url('/download/#windows-heading'));
  await main.getByRole('link', { name: 'Build from source', exact: true }).click();
  await expect(page).toHaveURL(url('/download/#source-heading'));

  await page.goto(url('/'));
  await main.getByRole('link', { name: 'Explore examples', exact: true }).click();
  await expect(page).toHaveURL(url('/examples/'));
  await main.getByRole('navigation', { name: 'Example workflows' })
    .getByRole('link', { name: 'Map coverage', exact: true }).click();
  await expect(page).toHaveURL(url('/examples/#wf-coverage'));
  await page.locator('section[aria-labelledby="wf-coverage"]')
    .locator(`a[href="${url('/docs/how-to/generate-and-export-coverage/')}"]`).click();
  await expect(page).toHaveURL(url('/docs/how-to/generate-and-export-coverage/'));
});

test('mobile navigation supports keyboard dismissal and resets when returning from desktop', async ({ page }) => {
  await page.setViewportSize({ width: 320, height: 740 });
  await page.goto(url('/examples/'));

  await page.keyboard.press('Tab');
  await expect(page.getByRole('link', { name: 'Skip to main content' })).toBeFocused();
  await page.keyboard.press('Enter');
  await expect(page.getByRole('main')).toBeFocused();

  const menuToggle = page.locator('#rc-menu-toggle');
  const mobileMenu = page.locator('#rc-mobile-menu');
  await expect(menuToggle).toBeVisible();
  await expect(mobileMenu).toBeHidden();
  await menuToggle.focus();
  await page.keyboard.press('Enter');
  await expect(menuToggle).toHaveAttribute('aria-expanded', 'true');
  await expect(mobileMenu.getByRole('link', { name: 'Examples' })).toHaveAttribute('aria-current', 'page');

  await page.keyboard.press('Tab');
  await expect(mobileMenu.getByRole('link').first()).toBeFocused();
  await page.keyboard.press('Escape');
  await expect(mobileMenu).toBeHidden();
  await expect(menuToggle).toBeFocused();
  await expect(menuToggle).toHaveAttribute('aria-expanded', 'false');
  expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBe(320);

  await menuToggle.click();
  await expect(mobileMenu).toBeVisible();
  await page.setViewportSize({ width: 1440, height: 900 });
  await expect(mobileMenu).toBeHidden();
  await expect(menuToggle).toHaveAttribute('aria-expanded', 'false');
  await page.setViewportSize({ width: 320, height: 740 });
  await expect(menuToggle).toBeVisible();
  await expect(menuToggle).toHaveAttribute('aria-expanded', 'false');
  await expect(mobileMenu).toBeHidden();
});

test('video guides link to a practice kit and a working companion example', async ({ page }) => {
  await page.setViewportSize({ width: 375, height: 812 });
  await page.goto(url('/'));
  await page.getByRole('button', { name: 'Menu' }).click();
  await page.getByRole('navigation', { name: 'Mobile navigation' }).getByRole('link', { name: 'Video Guides' }).click();

  await expect(page).toHaveURL(url('/videos/'));
  const episodes = page.getByRole('list', { name: 'Episodes' });
  await expect(episodes.getByRole('listitem')).toHaveCount(11);
  await episodes.getByRole('link', { name: /How High Should Your Antenna Be/ }).click();

  await expect(page).toHaveURL(url('/videos/03-antenna-height/'));
  const watchLink = page.getByRole('link', { name: 'Watch on YouTube' });
  await expect(watchLink).toBeVisible();
  await expect(watchLink).toHaveAttribute('href', 'https://www.youtube.com/watch?v=hWUR5976yRE');
  expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBe(375);

  const downloadLink = page.getByRole('link', { name: 'Download practice files (ZIP)' });
  const [download] = await Promise.all([page.waitForEvent('download'), downloadLink.click()]);
  expect(download.suggestedFilename()).toBe('Follow-along.zip');
  expect(await download.failure()).toBeNull();

  await page.getByRole('link', { name: 'Open the interactive height comparison' }).click();
  await expect(page.getByRole('heading', { name: 'North Bend, Washington' })).toBeVisible();
  await page.getByRole('link', { name: 'Reproduce the study' }).click();
  await expect(page).toHaveURL(url('/videos/03-antenna-height/#follow-along-near-north-bend'));
});

test('download page links to public GitHub releases and the current documentation snapshot', async ({ page }) => {
  await page.goto(url('/download/'));
  await expect(page.locator('h1')).toHaveText('Install RidgeCast');
  const releasesLink = page.locator(`a[href="${downloads.releasesUrl}"]`).first();
  await expect(releasesLink).toBeVisible();
  const release = latestRelease(process.env.RIDGECAST_LATEST_RELEASE);
  if (release) {
    await expect(page.getByRole('link', { name: `the latest stable release (${release.tag})` }))
      .toHaveAttribute('href', release.url);
  }
  await expect(page.getByRole('link', { name: downloads.snapshot.releaseNotesTitle }))
    .toHaveAttribute('href', url(downloads.releaseNotesSlug));
  for (const platform of ['linux-x64', 'macos-arm64']) {
    const archive = `${downloads.releasesUrl}/download/v0.6.0/RidgeCast-0.6.0-${platform}.tar.gz`;
    await expect(page.locator(`a[href="${archive}"]`)).toBeVisible();
    await expect(page.locator(`a[href="${archive}.sha256"]`)).toBeVisible();
  }

  await page.setViewportSize({ width: 320, height: 740 });
  expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBe(320);
});

test('examples and visual tour render the I-5 map screenshots and describe the illustrative links', async ({ page }) => {
  for (const route of ['/examples/', '/docs/visual-tour/']) {
    await page.goto(url(route));
    await expect(page.locator('main')).toContainText('I-5 corridor');
    await expect(page.locator('main')).toContainText('Road basemap');
    await expect(page.locator('main')).toContainText('Multiply');
    await expect(page.locator('main')).toContainText('illustrative');
    const images = page.locator('main img');
    const count = await images.count();
    expect(count).toBeGreaterThanOrEqual(6);
    for (let i = 0; i < count; i++) {
      const img = images.nth(i);
      await img.scrollIntoViewIfNeeded();
      await expect
        .poll(() => img.evaluate((el: HTMLImageElement) => el.complete && el.naturalWidth > 0))
        .toBe(true);
    }
  }
});

test('glossary deep link and wide reference table work cleanly on mobile', async ({ page }) => {
  await page.setViewportSize({ width: 375, height: 812 });
  await page.goto(url('/docs/glossary/#ridgecast-specific-terms'));
  await expect(page.locator('#ridgecast-specific-terms')).toBeVisible();

  await page.goto(url('/docs/data-and-caching/'));
  const tableCount = await page.locator('table').count();
  expect(tableCount).toBeGreaterThan(0);
  const overflowMobile = await page.evaluate(
    () => document.documentElement.scrollWidth > document.documentElement.clientWidth,
  );
  expect(overflowMobile).toBe(false);
});

test('documentation links to the interface modes and first-network tutorial', async ({ page }) => {
  await page.goto(url('/docs/'));

  const docsLink = page.getByRole('navigation', { name: 'Primary site navigation' })
    .getByRole('link', { name: 'Docs', exact: true });
  const sidebar = page.getByRole('navigation', { name: 'Main', exact: true });
  await sidebar.getByText('Check links and coverage', { exact: true }).click();
  await expect(sidebar.getByRole('link', { name: 'Generate and export a coverage map' })).toBeVisible();
  await expect(docsLink).toHaveAttribute('aria-current', 'page');
  await sidebar.getByRole('link', { name: 'Interface modes' }).click();
  await expect(page).toHaveURL(url('/docs/reference/controls-and-shortcuts/#interface-mode-basic-advanced-and-experimental'));
  await expect(docsLink).not.toHaveAttribute('aria-current', 'page');
  await expect(page.getByRole('heading', { name: 'Interface mode (Basic, Advanced and Experimental)' })).toBeVisible();
  await expect(page.getByRole('link', { name: 'Canonical source on GitHub' }))
    .toHaveAttribute('href', /\/docs\/reference\/controls-and-shortcuts\.md$/);

  await sidebar.getByRole('link', { name: 'Plan your first network' }).click();
  const guide = page.locator('main');
  await expect(guide).toContainText('Select Basic at the top right of the menu bar');
  await expect(guide).toContainText('Switch to Advanced at the top right to expose the Analysis menu');
});

test('the four legacy documentation entry URLs lead to their current guides', async ({ page }) => {
  for (const [oldPath, newPath] of [
    ['/README.html', '/docs/'],
    ['/README.html#complete-a-task', '/docs/#complete-a-task'],
    ['/visual-tour.html', '/docs/visual-tour/'],
    ['/tutorials/plan-your-first-network.html', '/docs/tutorials/plan-your-first-network/'],
    ['/releases/0.4.0.html', '/docs/project/release-0-4-0/'],
  ]) {
    await page.goto(url(oldPath));
    await expect(page).toHaveURL(url(newPath));
  }
});

test('a missing page offers a direct route back to the documentation', async ({ page }) => {
  const response = await page.goto(url('/missing-website-page/'));
  expect(response?.status()).toBe(404);
  const main = page.getByRole('main');
  await expect(main.getByRole('heading', { name: 'Page not found' })).toBeVisible();
  await main.getByRole('link', { name: 'Browse documentation' }).click();
  await expect(page).toHaveURL(url('/docs/'));
});

test('keyboard search finds user docs and excludes developer and work-log pages', async ({ page }) => {
  await page.setViewportSize({ width: 1440, height: 900 });
  await page.goto(url('/docs/'));

  const searchBtn = page.locator('button[data-open-modal]').first();
  await searchBtn.focus();
  await page.keyboard.press('Enter');

  const searchInput = page.locator('.pagefind-ui__search-input');
  await expect(searchInput).toBeVisible();
  await searchInput.focus();
  await expect(searchInput).toBeFocused();

  await searchInput.fill('Glossary');
  await expect(page.locator('.pagefind-ui__results')).toContainText('Glossary');

  await searchInput.fill('Application concurrency');
  await page.waitForTimeout(400);
  await expect(page.locator('.pagefind-ui__results')).not.toContainText('Application concurrency');

  await searchInput.fill('Coverage persistence implementation plan');
  await page.waitForTimeout(400);
  await expect(page.locator('.pagefind-ui__results')).not.toContainText('Coverage persistence implementation plan');

  await page.keyboard.press('Escape');
  await expect(searchInput).toBeHidden();
});
