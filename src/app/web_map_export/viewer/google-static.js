function installGooglePreview(preview, model, currentCoverage) {
    const button = $('open-google-preview');
    const dialog = $('google-preview');
    const status = $('google-preview-status');
    const image = $('google-preview-image');
    const overlay = $('google-preview-overlay');
    const ctx = overlay.getContext('2d');
    const { center, zoom, width, height, url } = preview;
    const [cx, cy] = project(center);
    const scale = 256 * 2 ** zoom;
    const coverage = [];
    let lastRecords;
    let loaded = false, pending = false;

    overlay.width = width;
    overlay.height = height;
    function pixels(x, y) {
        return [(x - cx) * scale + width / 2, (y - cy) * scale + height / 2];
    }
    // Keep geographic features together through the antimeridian and repeat them
    // only where a wrapped world is visible within this Google image.
    function copies(west, east, draw) {
        const half = (width / 2 + 8) / scale;
        for (let offset = Math.ceil(cx - half - east); offset <= cx + half - west; offset++) draw(offset);
    }
    const sites = model.sites.map((site) => ({ site, point: project(site.position) }));
    const links = model.pairs.flatMap((pair) => {
        const solid = pair.directions.length > 0 && pair.directions.every(({ snr_db }) => Number.isFinite(snr_db) && snr_db >= 0);
        return pair.lines.map((line) => ({ solid, points: line.map(project) }));
    });

    function draw() {
        ctx.clearRect(0, 0, width, height);
        ctx.save();
        // Google puts its logo and attribution along the bottom of the image.
        ctx.beginPath();
        ctx.rect(0, 0, width, height - 48);
        ctx.clip();
        ctx.globalAlpha = 0.68;
        for (const { raster, west, east, north, south } of coverage) {
            if (!raster.naturalWidth) continue;
            copies(west, east, (offset) => {
                ctx.drawImage(raster, ...pixels(west + offset, north), (east - west) * scale, (south - north) * scale);
            });
        }
        ctx.globalAlpha = 1;
        for (const { solid, points: [[x0, y0], [x1, y1]] } of links) {
            copies(Math.min(x0, x1), Math.max(x0, x1), (offset) => {
                ctx.beginPath();
                ctx.moveTo(...pixels(x0 + offset, y0));
                ctx.lineTo(...pixels(x1 + offset, y1));
                ctx.setLineDash([]);
                ctx.lineWidth = 4;
                ctx.strokeStyle = '#fff';
                ctx.stroke();
                ctx.setLineDash(solid ? [] : [5, 4]);
                ctx.lineWidth = 2;
                ctx.strokeStyle = solid ? '#07594c' : '#9b3800';
                ctx.stroke();
            });
        }
        ctx.setLineDash([]);
        for (const { site, point: [x, y] } of sites) {
            copies(x, x, (offset) => {
                ctx.beginPath();
                ctx.arc(...pixels(x + offset, y), 4, 0, 2 * Math.PI);
                ctx.fillStyle = site.enabled ? '#123f63' : '#454e53';
                ctx.fill();
                ctx.lineWidth = 2;
                ctx.strokeStyle = '#fff';
                ctx.stroke();
            });
        }
        ctx.restore();
    }

    image.addEventListener('load', () => {
        pending = false;
        loaded = image.naturalWidth === width * 2 && image.naturalHeight === height * 2;
        image.hidden = !loaded;
        status.textContent = loaded ? 'Loaded from Google' : 'Google returned an unexpected image. Check the key, website restrictions, and billing.';
    });
    image.addEventListener('error', () => {
        pending = false;
        status.textContent = 'Google basemap unavailable. Check the key, website restrictions, and connection. Close and reopen the preview to retry.';
        image.hidden = true;
    });
    button.addEventListener('click', () => {
        dialog.showModal();
        const records = currentCoverage();
        if (lastRecords !== records) {
            lastRecords = records;
            coverage.length = 0;
            for (const record of records) {
                const [west, north] = project(record.corners[0]);
                const [east, south] = project(record.corners[2]);
                const raster = new Image();
                raster.addEventListener('load', draw);
                raster.src = 'data:image/png;base64,' + record.png;
                coverage.push({ raster, west, east, north, south });
            }
        }
        $('google-preview-legend').replaceChildren(...Array.from($('coverage-summary').children, (node) => node.cloneNode(true)));
        draw();
        if (location.protocol !== 'https:') {
            status.textContent = 'Open this HTML from the HTTPS website allowed by the API key to load the Google image. This copy still shows the exported network on a plain background.';
        } else if (!loaded && !pending) {
            pending = true;
            status.textContent = 'Loading the Google basemap…';
            image.removeAttribute('src');
            image.src = url;
        }
    });
    $('close-google-preview').addEventListener('click', () => dialog.close());
    button.hidden = false;
}
