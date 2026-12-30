import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { existsSync } from 'node:fs';
import { mkdtemp, readFile, rm } from 'node:fs/promises';
import { createRequire } from 'node:module';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { after, before, test } from 'node:test';
import { fileURLToPath, pathToFileURL } from 'node:url';

const require = createRequire(new URL('../website/package.json', import.meta.url));
const { chromium, firefox } = require('playwright');
const root = fileURLToPath(new URL('../', import.meta.url));
const provider = 'https://tiles.openfreemap.org';
const hosted = 'https://ridgecast-fixture.test/shared/map.html';
const hostileName = 'West </script><img src=x onerror="window.bad=1"> & α';
const tilePng = Buffer.from(
    'iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAYAAABytg0kAAAAAXNSR0IArs4c6QAAAARnQU1BAACxjwv8YQUAAAAJcEhZcwAADsMAAA7DAcdvqGQAAAAQSURBVBhXY/j///9/BmQAAD3UA/0BtXjLAAAAAElFTkSuQmCC',
    'base64',
);
let browser, directory, file, html, googleFile, googleHtml, aggregateFile, remoteFile;

const googleEndpoint = 'https://maps.googleapis.com/maps/api/staticmap';

test('loads the signed Google image on request and aligns RF coverage over it', async () => {
    const { page, requests, pageErrors } = await openMap({ host: true, google: true });
    let received;
    try {
        await page.route(googleEndpoint + '?**', (route) => {
            received = route.request();
            return route.fulfill({ contentType: 'image/svg+xml', body: '<svg xmlns="http://www.w3.org/2000/svg" width="1280" height="960"><rect width="100%" height="100%" fill="#dce3dc"/></svg>' });
        });
        assert.equal(requests.filter((url) => url.startsWith(googleEndpoint)).length, 0);
        await page.getByRole('button', { name: 'Google Maps preview' }).click();
        await waitForText(page, '#google-preview-status', 'Loaded from Google');
        const url = new URL(received.url());
        assert.equal(url.searchParams.get('center'), '0.000000,0.000000');
        assert.equal(url.searchParams.get('zoom'), '10');
        assert.equal(url.searchParams.get('signature'), 'oAiqCsdQZN8IJBQWoy48WJSVawM=');
        assert.equal(received.headers().referer, 'https://ridgecast-fixture.test/');
        const layer = page.locator('#google-preview-overlay');
        await page.waitForFunction(() => {
            const canvas = document.querySelector('#google-preview-overlay');
            const alpha = (x, y) => canvas.getContext('2d').getImageData(x, y, 1, 1).data[3];
            return alpha(320, 275) > 0 && alpha(320, 460) === 0;
        });
        assert.ok(await layer.isVisible());
        await page.locator('#close-google-preview').click();
        await page.locator('#site-list button').first().click();
        await page.getByRole('button', { name: 'Google Maps preview' }).click();
        await waitForText(page, '#google-preview-legend', hostileName);
        await page.waitForFunction(() => {
            const ctx = document.querySelector('#google-preview-overlay').getContext('2d');
            return ctx.getImageData(245, 275, 1, 1).data[3] > 0
                && ctx.getImageData(395, 275, 1, 1).data[3] === 0;
        });
        assert.equal(requests.some((url) => url.startsWith(provider)), false);
        assert.deepEqual(pageErrors, []);
    } finally {
        await page.close();
    }
});

test('opening the Google preview from disk keeps the RF layer and skips the Google request', async () => {
    const { page, requests } = await openMap({ block: true, google: true });
    try {
        await page.getByRole('button', { name: 'Google Maps preview' }).click();
        await waitForText(page, '#google-preview-status', 'Open this HTML from the HTTPS website');
        await page.waitForFunction(() => document.querySelector('#google-preview-overlay')
            .getContext('2d').getImageData(320, 275, 1, 1).data[3] > 0);
        assert.equal(requests.some((url) => url.startsWith(googleEndpoint)), false);
        await page.keyboard.press('Escape');
        assert.equal(await page.locator('#google-preview').isVisible(), false);
        const west = await fixturePoint(page, -0.13, 0.04);
        await page.mouse.click(west.x, west.y);
        await waitForText(page, '#details-title', hostileName);
    } finally {
        await page.close();
    }
});

before(async () => {
    directory = await mkdtemp(join(tmpdir(), 'ridgecast-web-map-'));
    file = process.env.RIDGECAST_WEB_MAP_TEST_ARTIFACT || join(directory, 'network.html');
    googleFile = process.env.RIDGECAST_WEB_MAP_TEST_GOOGLE_ARTIFACT || join(directory, 'google.html');
    aggregateFile = process.env.RIDGECAST_WEB_MAP_TEST_AGGREGATE_ARTIFACT || join(directory, 'coverage.html');
    remoteFile = process.env.RIDGECAST_WEB_MAP_TEST_REMOTE_ARTIFACT || join(directory, 'remote.html');
    if ([file, googleFile, aggregateFile, remoteFile].some((path) => !existsSync(path))) {
        execFileSync('cargo', ['test', '--locked', '-p', 'ridgecast', '--lib', 'write_browser_fixture', '--', '--ignored'], {
            cwd: root,
            env: {
                ...process.env,
                RIDGECAST_BROWSER_FIXTURE: process.env.RIDGECAST_WEB_MAP_TEST_ARTIFACT ? join(directory, 'generated.html') : file,
                RIDGECAST_BROWSER_GOOGLE_FIXTURE: process.env.RIDGECAST_WEB_MAP_TEST_GOOGLE_ARTIFACT ? undefined : googleFile,
                RIDGECAST_BROWSER_AGGREGATE_FIXTURE: process.env.RIDGECAST_WEB_MAP_TEST_AGGREGATE_ARTIFACT ? join(directory, 'generated-coverage.html') : aggregateFile,
                RIDGECAST_BROWSER_AGGREGATE_REMOTE_FIXTURE: process.env.RIDGECAST_WEB_MAP_TEST_REMOTE_ARTIFACT ? undefined : remoteFile,
            },
            stdio: 'inherit',
        });
    }
    html = await readFile(file);
    googleHtml = await readFile(googleFile);
    const engine = process.env.RIDGECAST_BROWSER === 'firefox' ? firefox : chromium;
    const executablePath = process.env.RIDGECAST_BROWSER_EXECUTABLE;
    const channel = !executablePath && process.platform === 'win32' && engine === chromium
        && !existsSync(engine.executablePath()) ? 'msedge' : undefined;
    const args = engine === chromium ? ['--enable-unsafe-swiftshader'] : [];
    browser = await engine.launch({ executablePath, channel, args });
});

after(async () => {
    await browser?.close();
    if (directory) await rm(directory, { recursive: true, force: true });
});

async function openMap({
    block = false, host = false, noWebGl = false, google = false,
    aggregate, deviceScaleFactor = 1,
    hostedBytes = google ? googleHtml : html,
    viewport = { width: 1200, height: 850 },
} = {}) {
    const page = await browser.newPage({ viewport, deviceScaleFactor });
    page.setDefaultTimeout(8000);
    const requests = [], pageErrors = [];
    page.on('request', (request) => requests.push(request.url()));
    page.on('pageerror', (error) => pageErrors.push(error.message));
    if (noWebGl) {
        await page.addInitScript(() => {
            const original = HTMLCanvasElement.prototype.getContext;
            HTMLCanvasElement.prototype.getContext = function (name, ...args) {
                return name.startsWith('webgl') ? null : original.call(this, name, ...args);
            };
        });
    }
    await page.route(/^https?:/, (route) => route.abort());
    await page.route(hosted, (route) => route.fulfill({ contentType: 'text/html', body: hostedBytes }));
    const providerState = { block };
    await page.route(provider + '/**', async (route) => {
        if (providerState.block) return route.abort();
        const pathname = new URL(route.request().url()).pathname;
        const headers = { 'access-control-allow-origin': '*' };
        if (pathname === '/styles/positron') {
            return route.fulfill({ headers, json: {
                version: 8,
                sources: {
                    fixture: { type: 'raster', tiles: [provider + '/fixture/{z}/{x}/{y}.png'], tileSize: 256 },
                },
                layers: [{ id: 'fixture', type: 'raster', source: 'fixture' }],
            } });
        }
        assert.match(pathname, /^\/fixture\/\d+\/\d+\/\d+\.png$/);
        return route.fulfill({ headers, contentType: 'image/png', body: tilePng });
    });
    if (aggregate && !host) await page.context().setOffline(true);
    await page.goto(host ? hosted : pathToFileURL(aggregate ?? (google ? googleFile : file)).href);
    if (aggregate) await waitForText(page, '#coverage-summary', 'Unknown');
    else await page.locator('#site-list button').first().waitFor();
    return { page, requests, pageErrors, providerState };
}

const privateData = /private-[a-z]+-Q\d+|95842760[12]|11\.753926|-35\.957214|22\.635917|27\.92873|window\.bad=1/;

async function checkAggregate(page, requests, pageErrors) {
    const data = JSON.parse(await page.locator('#export-data').textContent());
    assert.deepEqual(Object.keys(data), ['aggregate']);
    assert.deepEqual(Object.keys(data.aggregate).sort(), [
        'bounds', 'cells', 'cutoff_db', 'direction', 'grid_resolution_m', 'legend', 'remote_background', 'schema_version', 'units',
    ]);
    for (const cell of data.aggregate.cells) assert.deepEqual(Object.keys(cell).sort(), ['band', 'polygon']);
    for (const entry of data.aggregate.legend) assert.deepEqual(Object.keys(entry).sort(), ['band', 'label', 'rgba']);
    assert.deepEqual(data.aggregate.cells.map((cell) => cell.band), ['Good', 'Fair', 'Marginal', 'Poor', 'Unknown']);
    assert.equal(data.aggregate.schema_version, 1);
    assert.equal(data.aggregate.units, 'dB');
    assert.equal(await page.evaluate(() => window.bad), undefined);
    assert.doesNotMatch(JSON.stringify(data), privateData);
    assert.doesNotMatch(await page.content(), privateData);
    assert.doesNotMatch(await page.locator('body').innerText(), privateData);
    assert.doesNotMatch(decodeURIComponent(requests.join(' ')), privateData);
    assert.equal(await page.locator('[download], #site-list, #link-list, #details, #google-preview, #open-google-preview').count(), 0);
    for (const control of ['site-toggle', 'link-toggle', 'serving-view']) {
        assert.ok(await page.locator('#' + control).isDisabled());
        assert.ok(await page.locator('#' + control).isHidden());
    }
    assert.deepEqual(pageErrors, []);
}

function hasCoverage() {
    const canvas = document.querySelector('#network-map');
    const data = canvas.getContext('2d').getImageData(0, 0, canvas.width, canvas.height).data;
    let good = false, unknown = false;
    for (let i = 0; i < data.length; i += 4 * 23) {
        if (!data[i + 3]) continue;
        good ||= data[i + 1] > 180 && data[i] < 5;
        unknown ||= data[i + 2] > 180 && data[i] > 125;
        if (good && unknown) return true;
    }
    return false;
}

for (const host of [false, true]) {
    test('coverage only keeps the map private at 2× ' + (host ? 'when hosted' : 'from disk offline'), async () => {
        const bytes = await readFile(aggregateFile);
        assert.doesNotMatch(bytes.toString(), privateData);
        const { page, requests, pageErrors } = await openMap({
            host, aggregate: aggregateFile, hostedBytes: bytes, deviceScaleFactor: 2,
            viewport: { width: 980, height: 720 },
        });
        try {
            await page.waitForFunction(hasCoverage);
            const canvas = page.locator('#network-map');
            const pixels = () => canvas.evaluate((map) => map.toDataURL());
            const initial = await pixels();
            assert.ok(await page.locator('#basemap-toggle').isDisabled());
            await canvas.focus();
            await page.keyboard.press('ArrowRight');
            await page.waitForFunction((before) => document.querySelector('#network-map').toDataURL() !== before, initial);
            await page.keyboard.press('Home');
            await page.waitForFunction((before) => document.querySelector('#network-map').toDataURL() === before, initial);
            await page.locator('#coverage-toggle').click();
            assert.ok(await page.locator('#coverage-opacity').isDisabled());
            await page.keyboard.press('Space');
            await page.waitForFunction(hasCoverage);
            await page.locator('#coverage-opacity').focus();
            await page.keyboard.press('ArrowRight');
            assert.equal(await page.locator('#opacity-value').textContent(), '71%');
            await checkAggregate(page, requests, pageErrors);
            assert.deepEqual(requests.filter((url) => /^https?:/.test(url)), host ? [hosted] : []);
        } finally {
            await page.close();
        }
    });
}

test('coverage tiles require both author and reader consent, with offline fallback', async () => {
    const { page, requests, pageErrors, providerState } = await openMap({
        host: true, aggregate: remoteFile, hostedBytes: await readFile(remoteFile), block: true,
    });
    try {
        await page.waitForFunction(hasCoverage);
        assert.deepEqual(requests.filter((url) => /^https?:/.test(url)), [hosted]);
        await waitForText(page, '#coverage-summary', 'IP address');
        const toggle = page.locator('#basemap-toggle');
        await toggle.click();
        await waitForText(page, '#basemap-status', 'unavailable');
        await page.waitForFunction(hasCoverage);
        await toggle.click();
        providerState.block = false;
        await toggle.click();
        await page.waitForFunction(() => document.querySelector('#basemap-status').dataset.state === 'ready');
        assert.ok(requests.some((url) => url.startsWith(provider + '/fixture/')));
        for (const url of requests.filter((url) => /^https?:/.test(url))) {
            assert.ok(url === hosted || url.startsWith(provider + '/'));
            assert.equal(new URL(url).search, '');
        }
        await checkAggregate(page, requests, pageErrors);
    } finally {
        await page.close();
    }
});

async function waitForText(page, selector, fragment) {
    await page.waitForFunction(({ selector, fragment }) => {
        return document.querySelector(selector)?.textContent.includes(fragment);
    }, { selector, fragment });
}

// Use the fixture's published Mercator bounds to pick map targets without a viewer test hook.
async function fixturePoint(page, longitude, latitude) {
    const canvas = await page.locator('#network-map').boundingBox();
    const tools = await page.locator('.map-tools').boundingBox();
    const footer = await page.locator('.map-footer').boundingBox();
    const mercatorY = (lat) => Math.asinh(Math.tan(lat * Math.PI / 180)) * 180 / Math.PI;
    const top = Math.max(48, tools.y + tools.height - canvas.y + 10);
    const bottom = Math.max(48, canvas.y + canvas.height - footer.y + 8);
    const scale = Math.min((canvas.width - 96) / 0.44, (canvas.height - top - bottom) / (2 * mercatorY(0.16)));
    return {
        x: canvas.x + canvas.width / 2 + longitude * scale,
        y: canvas.y + (canvas.height + top - bottom) / 2 - mercatorY(latitude) * scale,
    };
}

test('switches between one radio’s fade margin and the network’s serving sites', async () => {
    const { page, pageErrors } = await openMap({ block: true });
    try {
        const map = page.locator('#network-map');
        const west = await fixturePoint(page, -0.10, -0.045);
        const east = await fixturePoint(page, 0.10, -0.045);
        const canvas = await map.boundingBox();
        const points = [west, east].map(({ x, y }) => [x - canvas.x, y - canvas.y]);
        const expectCoverage = async (expected) => page.waitForFunction(({ points, expected }) => {
            const ctx = document.querySelector('#network-map').getContext('2d');
            return points.every(([x, y], index) =>
                (ctx.getImageData(x * devicePixelRatio, y * devicePixelRatio, 1, 1).data[3] > 0) === expected[index]);
        }, { points, expected });
        await waitForText(page, '#coverage-title', 'Best serving site');
        await expectCoverage([true, true]);

        await page.locator('#site-list button').first().click();
        await waitForText(page, '#coverage-title', 'Fade margin');
        await waitForText(page, '#coverage-summary', hostileName);
        await expectCoverage([true, false]);

        await page.locator('#site-list button', { hasText: 'East' }).click();
        await waitForText(page, '#coverage-title', 'Fade margin');
        await expectCoverage([false, true]);

        await page.getByRole('button', { name: 'Best serving site' }).click();
        await waitForText(page, '#coverage-title', 'Best serving site');
        await expectCoverage([true, true]);

        await page.locator('#site-list button', { hasText: 'South' }).click();
        await waitForText(page, '#coverage-summary', 'No coverage');
        await expectCoverage([false, false]);
        await map.focus();
        await page.keyboard.press('Escape');
        await waitForText(page, '#coverage-title', 'Best serving site');
        await expectCoverage([true, true]);
        assert.deepEqual(pageErrors, []);
    } finally {
        await page.close();
    }
});

test('starts on the radio selected when the map was exported', async () => {
    const hostedBytes = html.toString().replace('"initial_site":null', '"initial_site":2');
    const { page, pageErrors } = await openMap({ host: true, block: true, hostedBytes });
    try {
        await waitForText(page, '#details-title', 'East');
        await waitForText(page, '#coverage-summary', 'Two-way coverage · East');
        assert.equal(await page.locator('#serving-view').getAttribute('aria-pressed'), 'false');
        const empty = await fixturePoint(page, 0.0, 0.10);
        await page.mouse.click(empty.x, empty.y);
        await waitForText(page, '#coverage-title', 'Best serving site');
        assert.equal(await page.locator('#serving-view').getAttribute('aria-pressed'), 'true');
        assert.deepEqual(pageErrors, []);
    } finally {
        await page.close();
    }
});

test('labels the selected site coverage as uplink when the source run used receive coverage', async () => {
    const hostedBytes = html.toString()
        .replace('"initial_site":null', '"initial_site":2')
        .replace('"direction_label":"Two-way"', '"direction_label":"Uplink (RX)"');
    const { page } = await openMap({ host: true, block: true, hostedBytes });
    try {
        await waitForText(page, '#coverage-summary', 'Uplink (RX) coverage · East');
    } finally {
        await page.close();
    }
});

test('opens offline from disk and keeps embedded coverage, site details and profiles interactive', async () => {
    const { page, requests, pageErrors } = await openMap({ block: true });
    try {
        await waitForText(page, '#basemap-status', 'Basemap unavailable');
        const west = await fixturePoint(page, -0.13, 0.04);
        await page.mouse.click(west.x, west.y);
        await waitForText(page, '#details-title', hostileName);
        assert.equal(await page.locator('#details-title').textContent(), hostileName);
        assert.equal(await page.locator('#details img').count(), 0);
        assert.equal(await page.evaluate(() => window.bad), undefined);

        const link = await fixturePoint(page, -0.03, 0.04);
        await page.mouse.click(link.x, link.y);
        await waitForText(page, '#details', 'Margin above receiver noise floor');
        const directions = await page.locator('#details .direction').allTextContents();
        assert.equal(directions.length, 2);
        assert.match(directions[0], /14\.5 dB/);
        assert.match(directions[0], /Alternate synthetic model/);
        assert.match(directions[0], /8\.5 dB/);
        assert.match(directions[1], /6\.5 dB/);
        assert.ok(await page.locator('#profile-chart').isVisible());
        await waitForText(page, '#details', 'Margin above noise floor');
        await waitForText(page, '#details', 'Synthetic terrain');
        await waitForText(page, '#profile-summary', 'Prepared');

        const southButton = page.locator('#site-list button', { hasText: 'South' });
        await southButton.focus();
        await page.keyboard.press('Enter');
        await waitForText(page, '#details-title', 'South');
        assert.equal(await southButton.getAttribute('aria-pressed'), 'true');

        await page.locator('#link-list button', { hasText: 'South' }).click();
        await waitForText(page, '#details', 'Terrain samples unavailable');
        assert.equal(await page.locator('#profile-chart').count(), 0);
        await waitForText(page, '#coverage-summary', 'Terrain unavailable');
        const map = page.locator('#network-map');
        assert.equal(await map.getAttribute('tabindex'), '0');

        const canvas = await map.boundingBox();
        const sample = await fixturePoint(page, -0.06, -0.045);
        const alpha = () => map.evaluate((c, xy) => {
            return c.getContext('2d').getImageData(xy[0] * devicePixelRatio, xy[1] * devicePixelRatio, 1, 1).data[3];
        }, [sample.x - canvas.x, sample.y - canvas.y]);
        await page.waitForFunction((xy) => {
            const c = document.querySelector('#network-map');
            return c.getContext('2d').getImageData(xy[0] * devicePixelRatio, xy[1] * devicePixelRatio, 1, 1).data[3] > 0;
        }, [sample.x - canvas.x, sample.y - canvas.y]);
        await page.locator('#coverage-toggle').uncheck();
        await page.waitForTimeout(100);
        assert.equal(await alpha(), 0);
        await page.locator('#coverage-toggle').check();
        await page.locator('#coverage-opacity').focus();
        await page.keyboard.press('Home');
        await page.waitForTimeout(100);
        assert.equal(await alpha(), 0);
        await page.locator('#coverage-opacity').press('End');
        await page.waitForTimeout(100);
        assert.ok(await alpha() > 0);

        await page.locator('#link-toggle').uncheck();
        await page.mouse.click(link.x, link.y);
        await waitForText(page, '#details-title', 'Select a site or link');
        await page.locator('#site-toggle').uncheck();
        await page.mouse.click(west.x, west.y);
        await waitForText(page, '#details-title', 'Select a site or link');
        await page.locator('#link-toggle').check();
        await page.locator('#site-toggle').check();

        await page.locator('#zoom-in').click();
        await page.locator('#reset-view').focus();
        const tooltip = page.locator('[role=tooltip]', { hasText: 'Fit the map' });
        assert.ok(await tooltip.isVisible());
        await page.keyboard.press('Enter');
        await page.mouse.click(west.x, west.y);
        await waitForText(page, '#details-title', hostileName);
        assert.equal(requests.filter((url) => url.startsWith('https:')).length, 1);
        assert.deepEqual(pageErrors, []);
    } finally {
        await page.close();
    }
});

test('HTTPS-hosted bytes load only allowed basemap resources and survive later failures', async () => {
    const { page, requests, pageErrors, providerState } = await openMap({ host: true });
    try {
        await waitForText(page, '#basemap-status', 'OpenFreeMap');
        await page.waitForFunction(() => document.querySelector('#basemap-status').dataset.state === 'ready');
        const tileCount = () => requests.filter((url) => url.startsWith(provider + '/fixture/')).length;
        assert.ok(tileCount() > 0);
        const originalCount = tileCount();
        providerState.block = true;
        await page.locator('#zoom-in').click();
        await waitForText(page, '#basemap-status', 'unavailable');
        assert.ok(tileCount() > originalCount);
        const link = await fixturePoint(page, -0.03, 0.04);
        await page.locator('#reset-view').click();
        await page.mouse.click(link.x, link.y);
        assert.ok(await page.locator('#profile-chart').isVisible());
        await page.locator('#basemap-toggle').uncheck();
        await waitForText(page, '#basemap-status', 'Basemap off');
        for (const url of requests.filter((url) => url.startsWith('https:'))) {
            assert.ok(url === hosted || new URL(url).origin === provider, url);
        }
        assert.ok(await page.getByRole('link', { name: 'OpenStreetMap contributors' }).isVisible());
        assert.deepEqual(pageErrors, []);
    } finally {
        await page.close();
    }
});

test('WebGL failure leaves the map and details usable and sends no basemap requests', async () => {
    const { page, requests, pageErrors } = await openMap({ noWebGl: true });
    try {
        await waitForText(page, '#basemap-status', 'WebGL');
        const west = await fixturePoint(page, -0.13, 0.04);
        await page.mouse.click(west.x, west.y);
        await waitForText(page, '#details-title', hostileName);
        assert.deepEqual(requests.filter((url) => url.startsWith(provider)), []);
        assert.deepEqual(pageErrors, []);
    } finally {
        await page.close();
    }
});

test('global Fit keeps distant sites on a narrow mobile map with the basemap aligned', async () => {
    const longitudes = [-135, -45, 45, 135];
    const names = ['West', 'Central West', 'Central East', 'East'];
    const hostedBytes = html.toString().replace(
        /(<script id="export-data" type="application\/json">)(.*?)(<\/script>)/s,
        (_, start, payload, end) => {
            const data = JSON.parse(payload);
            const site = data.model.sites[0];
            data.model.sites = longitudes.map((longitude, index) => ({
                ...site, id: index + 1, name: names[index], position: [longitude, 0],
            }));
            data.model.bounds = [[-135, -1], [135, 1]];
            data.model.pairs = [];
            data.model.coverage = null;
            data.images = [];
            data.profiles = [];
            return start + JSON.stringify(data) + end;
        },
    );
    const { page, pageErrors } = await openMap({
        host: true, hostedBytes, viewport: { width: 360, height: 780 },
    });
    try {
        await page.waitForFunction(() => document.querySelector('#basemap-status').dataset.state === 'ready');
        const panel = await page.locator('#network-map').boundingBox();
        const basemap = await page.locator('#basemap').boundingBox();
        const projectedWorldWidth = (panel.width - 96) * 360 / 270;
        assert.ok(basemap.height < panel.height);
        assert.ok(Math.abs(basemap.height - projectedWorldWidth) < 2);
        assert.ok(Math.abs(panel.y + panel.height / 2 - (basemap.y + basemap.height / 2)) < 1);
        for (const [index, longitude] of longitudes.entries()) {
            const x = panel.x + panel.width / 2 + longitude / 360 * projectedWorldWidth;
            const y = panel.y + panel.height / 2;
            await page.mouse.click(x, y);
            await waitForText(page, '#details-title', names[index]);
            assert.equal(await page.locator('#details-title').textContent(), names[index]);
        }
        assert.deepEqual(pageErrors, []);
    } finally {
        await page.close();
    }
});
