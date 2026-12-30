const $ = (id) => document.getElementById(id);

function element(tag, text) {
    const node = document.createElement(tag);
    if (text !== undefined) node.textContent = text;
    return node;
}

function measure(number, unit, digits = 1) {
    return Number.isFinite(number) ? number.toFixed(digits) + ' ' + unit : 'Unavailable';
}

function metrics(rows) {
    const list = element('dl');
    for (const [name, value] of rows) list.append(element('dt', name), element('dd', value));
    return list;
}

function pairId(key) {
    return key.a + ':' + key.b;
}

function mapControls() {
    const controls = {
        basemap: $('basemap'),
        tools: document.querySelector('.map-tools'),
        footer: document.querySelector('.map-footer'),
        status: $('basemap-status'),
        basemapToggle: $('basemap-toggle'),
        coverageToggle: $('coverage-toggle'),
        coverageOpacity: $('coverage-opacity'),
        siteToggle: $('site-toggle'),
        linkToggle: $('link-toggle'),
        zoomIn: $('zoom-in'),
        zoomOut: $('zoom-out'),
        reset: $('reset-view'),
        hover: $('map-hover'),
    };
    const opacityOutput = $('opacity-value');
    function updateOpacity() {
        controls.coverageOpacity.disabled = !controls.coverageToggle.checked;
        opacityOutput.value = controls.coverageOpacity.value + '%';
    }
    controls.coverageToggle.addEventListener('input', updateOpacity);
    controls.coverageOpacity.addEventListener('input', updateOpacity);
    updateOpacity();
    return controls;
}

function appendLegend(coverageSummary, entries) {
    const legend = element('ul');
    legend.className = 'coverage-legend';
    for (const { label, rgba: [red, green, blue, alpha] } of entries ?? []) {
        const sample = element('li');
        const swatch = element('i');
        swatch.className = 'swatch';
        swatch.style.backgroundColor = 'rgba(' + [red, green, blue, alpha / 255].join(',') + ')';
        sample.append(swatch, label);
        legend.append(sample);
    }
    if (legend.children.length) coverageSummary.append(legend);
}

function startAggregate(map) {
    if (map.schema_version !== 1 || !map.cells?.length) throw new Error('No supported coverage cells.');
    const controls = mapControls();
    document.title = 'Coverage only · RidgeCast';
    $('network-title').textContent = 'Coverage only';
    $('network-count').textContent = map.direction + ' · ' + map.cells.length + ' cells';
    for (const toggle of [controls.siteToggle, controls.linkToggle]) {
        toggle.checked = false;
        toggle.disabled = true;
        toggle.closest('label').hidden = true;
    }
    $('details').remove();
    document.querySelector('.network-list').remove();
    document.querySelector('.sidebar').setAttribute('aria-label', 'Coverage information');
    $('serving-view').disabled = true;
    $('open-google-preview').remove();
    $('google-preview').remove();
    controls.basemapToggle.checked = false;
    controls.basemapToggle.disabled = !map.remote_background;
    $('basemap-help').textContent = map.remote_background
        ? 'Request tiles from OpenFreeMap. This reveals your IP address and the area in view.'
        : 'The author disabled remote backgrounds. No tiles are requested.';
    document.querySelector('.attribution').hidden = !map.remote_background;
    $('reset-help').textContent = 'Fit the map to the shared coverage cells.';
    $('coverage-help').textContent = 'Show aggregate fade margin bands and cells with no estimate.';
    $('coverage-title').textContent = 'Strongest fade margin';
    const summary = $('coverage-summary');
    summary.replaceChildren(
        element('p', 'Colors show the strongest predicted margin above the receiver noise floor in each cell. A positive margin does not guarantee decoding.'),
        metrics([['Cell radius', map.grid_resolution_m + ' m'], ['Cutoff', map.cutoff_db + ' ' + map.units]]),
        element('p', 'Unknown means no estimate was available. Blank areas have no shared cells.'),
    );
    appendLegend(summary, map.legend);
    summary.append(element('p', map.remote_background
        ? 'Turning on Basemap requests OpenFreeMap tiles and reveals your IP address and the area in view.'
        : 'This map works offline without remote tiles.'));
    const canvas = $('network-map');
    canvas.title = 'Drag to pan. Scroll or pinch to zoom. Use the arrow keys to pan, plus and minus to zoom, or Home to fit.';
    canvas.setAttribute('aria-label', 'Interactive coverage map. ' + canvas.title);
    createNetworkMap(canvas, controls, map, () => '', () => {});
}

function start({ model, images, profiles, google_preview: googlePreview }) {
    if (model.schema_version !== 1) throw new Error('Unsupported network map format');
    const { title, sites, pairs, coverage, notices } = model;
    const siteById = new Map(sites.map((site) => [site.id, site]));
    const profileByPair = new Map(profiles.map(([key, profile]) => [pairId(key), profile]));
    const siteName = (id) => siteById.get(id)?.name || 'Site ' + id;
    const directionName = (source, target) => siteName(source) + ' → ' + siteName(target);
    const pairName = (pair) => siteName(pair.key.a) + ' ↔ ' + siteName(pair.key.b);
    const describe = ({ type, value }) => type === 'site' ? value.name : pairName(value);
    const plural = (count, unit) => count + ' ' + unit + (count === 1 ? '' : 's');
    const detailsTitle = $('details-title'), detailsKind = $('details-kind'), content = $('detail-content');
    const buttonByFeature = new Map();
    const imagesBySite = new Map();
    const emptyLayer = [];
    let activeImages = emptyLayer;
    for (const image of images) {
        const id = image.site_id ?? null;
        if (!imagesBySite.has(id)) imagesBySite.set(id, []);
        imagesBySite.get(id).push(image);
    }
    let currentButton, disconnectChart;

    document.title = title + ' · RidgeCast';
    $('network-title').textContent = title;
    $('network-count').textContent = plural(sites.length, 'site') + ' · ' + plural(pairs.length, 'link');
    $('sites-count').textContent = sites.length;
    $('links-count').textContent = pairs.length;

    function showSite(site) {
        const [longitude, latitude] = site.position;
        const fields = [
            ['Role', site.kind],
            ['State', site.kind.toLowerCase() === 'marker' ? 'Marker' : site.enabled ? 'Enabled' : 'Disabled'],
            ['Latitude', latitude.toFixed(6) + '°'],
            ['Longitude', longitude.toFixed(6) + '°'],
        ];
        if (site.kind.toLowerCase() !== 'marker') {
            fields.push(
                ['Antenna mounting height', measure(site.antenna_height_m, 'm')],
                ['Height reference', site.height_reference ?? 'Unavailable'],
                ['Transmit power', measure(site.tx_power_dbm, 'dBm')],
                ['Receiver sensitivity', measure(site.rx_sensitivity_dbm, 'dBm')],
                ['Antenna gain', measure(site.antenna_gain_dbi, 'dBi')],
            );
        }
        content.append(metrics(fields));
        const attributes = Object.entries(site.fields);
        if (attributes.length) content.append(element('h3', 'Site attributes'), metrics(attributes));
    }

    function showPair(pair) {
        const profile = profileByPair.get(pairId(pair.key));
        content.append(element('p', 'Path length ' + measure(pair.distance_m / 1000, 'km', 2)),
            element('h3', 'Link profile'));
        if (profile?.status === 'available' && profile.distance_m?.length > 1) {
            const chart = profileChart(profile);
            content.append(chart.plot);
            disconnectChart = chart.disconnect;
        } else {
            content.append(element('p', profile?.reason || 'Profile was not included in this export.'));
        }
        content.append(element('h3', 'Directional results'));
        const { a, b } = pair.key;
        for (const [source, target] of [[a, b], [b, a]]) {
            const card = element('section');
            card.className = 'direction';
            card.append(element('h4', directionName(source, target)));
            const match = (direction) => direction.source_id === source && direction.target_id === target;
            const records = pair.directions.filter(match);
            if (records.length) {
                card.append(element('p', records.length === 1 ? 'Stored result' : 'Stored results'));
                for (const record of records) card.append(metrics([
                    ['Propagation model', record.model || 'Unavailable'],
                    ['Margin above receiver noise floor', measure(record.snr_db, 'dB')],
                    ['Received signal', measure(record.rsl_dbm, 'dBm')],
                    ['Path loss', measure(record.path_loss_db, 'dB')],
                ]));
            } else {
                card.append(element('p', 'No stored result for this direction.'));
            }
            const prepared = profile?.directions?.find(match);
            if (prepared) {
                card.append(element('p', 'Profile result'));
                if (prepared.reason) card.append(element('p', prepared.reason));
                else card.append(metrics([
                    ['Margin above noise floor', measure(prepared.snr_db, 'dB')],
                    ['Noise floor', measure(prepared.reference_level_dbm, 'dBm')],
                    ['Received signal', measure(prepared.rsl_dbm, 'dBm')],
                    ['Path loss', measure(prepared.path_loss_db, 'dB')],
                    ['Clutter loss', measure(prepared.clutter_loss_db, 'dB')],
                ]));
            } else if (profile?.status === 'available') {
                card.append(element('p', 'Profile result unavailable for this direction.'));
            }
            content.append(card);
        }
    }

    function select(item, fromList, focus = true) {
        disconnectChart?.();
        disconnectChart = undefined;
        currentButton?.setAttribute('aria-pressed', 'false');
        currentButton = item && buttonByFeature.get(item.value);
        currentButton?.setAttribute('aria-pressed', 'true');
        detailsKind.hidden = !item;
        content.replaceChildren();
        if (!item) {
            detailsTitle.textContent = 'Select a site or link';
            content.append(element('p', 'Select a marker or line on the map, or choose one from the network list.'));
        } else {
            detailsKind.textContent = item.type === 'site' ? 'Site' : 'Link';
            detailsTitle.textContent = describe(item);
            if (item.type === 'site') showSite(item.value);
            else showPair(item.value);
            if (focus) detailsTitle.focus({ preventScroll: !fromList });
        }
        map.emphasize(item, fromList);
        showCoverage(item?.type === 'site' ? item.value : undefined);
    }

    function featureList(container, type, values) {
        const group = document.createDocumentFragment();
        for (const value of values) {
            const item = { type, value };
            const entry = element('li');
            const key = element('button', describe(item));
            key.type = 'button';
            key.title = type === 'site'
                ? (imagesBySite.has(value.id) ? 'Show this site’s details and only its fade-margin coverage.' : 'Show this site’s location, antenna and radio information.')
                : 'Show the calculated results in each direction and the terrain chart if it was included.';
            key.setAttribute('aria-controls', 'details');
            key.setAttribute('aria-pressed', 'false');
            key.addEventListener('click', () => select(item, true));
            buttonByFeature.set(value, key);
            entry.append(key);
            group.append(entry);
        }
        if (!values.length) group.append(element('li', 'No calculated links.'));
        container.append(group);
    }

    const controls = mapControls();
    const coverageSummary = $('coverage-summary');
    const serving = $('serving-view');
    $('serving-control').hidden = !coverage;
    serving.addEventListener('click', () => select(undefined, false));

    function showCoverage(site) {
        if (!coverage) return;
        const records = imagesBySite.get(site?.id ?? null) ?? emptyLayer;
        if (records !== activeImages) {
            activeImages = records;
            map.setCoverage(records);
        }
        serving.setAttribute('aria-pressed', String(!site));
        $('coverage-title').textContent = site ? 'Fade margin' : 'Best serving site';
        if (site) {
            const direction = coverage.direction_label ? coverage.direction_label + ' coverage' : 'Coverage';
            coverageSummary.replaceChildren(element('p', direction + ' · ' + site.name));
            coverageSummary.append(element('p', records.length
                ? 'Colors show how far the predicted signal is above the receiver noise floor. A positive margin does not guarantee the radio can decode it.'
                : 'No coverage is available for this site.'));
        } else {
            coverageSummary.replaceChildren(element('p', coverage.description));
            coverageSummary.append(metrics([
                ['Grid cell radius', measure(coverage.grid_resolution_m, 'm', 0)],
                ['Visible cells', String(coverage.visible_cells)],
                ['Unavailable path evaluations', String(coverage.unavailable_paths)],
                ['Surface-height fallbacks', String(coverage.surface_fallback_radios)],
            ]));
            if (coverage.contributors?.length) coverageSummary.append(element('p', 'Contributing sites · ' + coverage.contributors.join(', ')));
            if (!records.length) coverageSummary.append(element('p', 'The completed run produced no network coverage to display.'));
        }
        appendLegend(coverageSummary, site ? (records.length ? coverage.fade_legend : []) : coverage.legend);
    }
    if (!images.length) {
        controls.coverageToggle.checked = false;
        controls.coverageToggle.disabled = true;
        $('coverage-help').textContent = coverage ? 'The completed run produced no coverage shape to display.' : 'This HTML file contains no coverage layer.';
        controls.coverageOpacity.disabled = true;
    }
    if (notices.length) {
        $('notice-list').append(...notices.map((notice) => element('li', notice)));
        $('export-notices').hidden = false;
    }
    featureList($('site-list'), 'site', sites);
    featureList($('link-list'), 'link', pairs);
    if (googlePreview) {
        controls.basemapToggle.checked = false;
        controls.basemapToggle.closest('label').hidden = true;
        $('basemap-footer').querySelector('.attribution').hidden = true;
        installGooglePreview(googlePreview, model, () => activeImages);
    }
    const map = createNetworkMap($('network-map'), controls, model, describe, select);
    const initialSite = siteById.get(model.initial_site);
    select(initialSite ? { type: 'site', value: initialSite } : undefined, false, false);
}

try {
    const data = JSON.parse($('export-data').textContent);
    if (data.aggregate) startAggregate(data.aggregate);
    else start(data);
} catch (error) {
    const notice = element('p', 'RidgeCast could not open this network map. ' + error.message);
    notice.className = 'fatal';
    notice.setAttribute('role', 'alert');
    document.body.append(notice);
}
