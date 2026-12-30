const tileOrigin = 'https://tiles.openfreemap.org';
const earthLatitude = 85.0511287798066;
const minZoom = -2;
const clamp = (value, min, max) => Math.min(max, Math.max(min, value));
const pixelsPerWorld = (zoom) => 512 * 2 ** zoom;

function project([longitude, latitude]) {
    const radians = clamp(latitude, -earthLatitude, earthLatitude) * Math.PI / 180;
    return [(longitude + 180) / 360, (1 - Math.asinh(Math.tan(radians)) / Math.PI) / 2];
}

function unproject(x, y) {
    return [x * 360 - 180, Math.atan(Math.sinh((1 - 2 * y) * Math.PI)) * 180 / Math.PI];
}

function createBasemap(container, status) {
    let map, timer, lastView, lastMapHeight;
    function show(state, message) {
        status.dataset.state = state;
        status.textContent = message;
    }
    function resizeViewport(view) {
        const [, , zoom, width, height] = view;
        // MapLibre constrains zoom so the viewport never extends beyond a pole.
        // Center a shorter basemap at world-scale zooms while the overlay fills the panel.
        const mapHeight = Math.min(height, Math.floor(pixelsPerWorld(zoom)));
        if (lastView && lastView[3] === width && lastView[4] === height && lastMapHeight === mapHeight) return;
        container.style.top = (height - mapHeight) / 2 + 'px';
        container.style.height = mapHeight + 'px';
        lastMapHeight = mapHeight;
        map?.resize();
    }
    function sync(view) {
        if (!map) return;
        const [x, y, zoom] = view;
        resizeViewport(view);
        if (!lastView || lastView[0] !== x || lastView[1] !== y || lastView[2] !== zoom || lastView[4] !== view[4]) {
            map.jumpTo({ center: unproject(x, y), zoom });
        }
        lastView = view;
    }
    function setEnabled(enabled, view) {
        clearTimeout(timer);
        if (map) map.remove();
        map = undefined;
        lastView = undefined;
        if (!enabled) {
            show('off', 'Basemap off');
            return;
        }
        show('loading', 'Loading OpenFreeMap…');
        try {
            const [x, y, zoom] = view;
            resizeViewport(view);
            const instance = new maplibregl.Map({
                container,
                style: tileOrigin + '/styles/positron',
                center: unproject(x, y),
                zoom,
                interactive: false,
                trackResize: false,
                attributionControl: false,
                minZoom,
                maxZoom: 22,
                maxPitch: 0,
                fadeDuration: 0,
            });
            map = instance;
            let loaded = false, failed = false;
            instance.on('error', (event) => {
                if (map !== instance || event.error?.name === 'AbortError') return;
                clearTimeout(timer);
                failed = true;
                show('failed', loaded ? 'Some basemap tiles are unavailable.' : 'Basemap unavailable. The shared network still works. Toggle Basemap to retry.');
            });
            instance.on('webglcontextlost', () => {
                clearTimeout(timer);
                show('failed', 'Basemap unavailable because WebGL graphics were interrupted. You can still explore the shared network.');
            });
            instance.on('idle', () => {
                if (map !== instance || failed) return;
                clearTimeout(timer);
                loaded = true;
                show('ready', 'OpenFreeMap');
            });
            timer = setTimeout(() => {
                if (map === instance && !loaded && !failed) show('loading', 'OpenFreeMap is taking longer to load.');
            }, 8000);
        } catch {
            container.replaceChildren();
            show('failed', 'Basemap unavailable because WebGL graphics could not start. You can still explore the shared network.');
        }
    }
    return { setEnabled, sync };
}

function distanceToLine(x, y, x0, y0, x1, y1) {
    const dx = x1 - x0, dy = y1 - y0;
    const lengthSquared = dx * dx + dy * dy;
    const t = lengthSquared > 0 ? clamp(((x - x0) * dx + (y - y0) * dy) / lengthSquared, 0, 1) : 0;
    return Math.hypot(x - x0 - t * dx, y - y0 - t * dy);
}

// Keep projected coordinates near the origin to preserve small cells at high zoom.
// Drawing one compound path per band also avoids seams between adjacent hexes.
function coveragePaths({ bounds, cells, legend }) {
    if (!cells) return;
    const [west, north] = project([bounds[0][0], bounds[1][1]]);
    const [east] = project(bounds[1]);
    const bands = new Map(legend.map(({ band, rgba: [r, g, b, a] }) => [
        band, { path: new Path2D(), fill: 'rgba(' + [r, g, b, a / 255].join(',') + ')' },
    ]));
    for (const { polygon, band } of cells) {
        const { path } = bands.get(band);
        for (let i = 0; i < polygon.length; i++) {
            const [x, y] = project(polygon[i]);
            const dx = x - west + (x < west ? 1 : 0);
            if (i === 0) path.moveTo(dx, y - north);
            else path.lineTo(dx, y - north);
        }
        path.closePath();
    }
    return { west, east, north, bands };
}

function createNetworkMap(canvas, controls, model, describe, select) {
    const ctx = canvas.getContext('2d');
    const { basemapToggle, coverageToggle, coverageOpacity, siteToggle, linkToggle, hover } = controls;
    const basemap = createBasemap(controls.basemap, controls.status);
    const features = {
        sites: (model.sites ?? []).map((site) => ({ site, point: project(site.position) })),
        lines: (model.pairs ?? []).flatMap((pair) => pair.lines.map((line) => ({ pair, points: line.map(project) }))),
    };
    const coverage = coveragePaths(model);
    let rasters = [];
    function setCoverage(records) {
        rasters = records.map((record) => {
            const image = new Image();
            image.onload = () => invalidate();
            image.src = 'data:image/png;base64,' + record.png;
            return {
                image,
                northwest: project(record.corners[0]),
                southeast: project(record.corners[2]),
            };
        });
        invalidate();
    }
    let width = 0, height = 0, zoom = 0, x = 0.5, y = 0.5;
    let selected, frame;
    let visibleSites = [], visibleLines = [];
    const pointers = new Map();
    let dragStart, moved = false;

    const worldSize = () => pixelsPerWorld(zoom);
    const view = () => [x, y, zoom, width, height];
    const wrap = (worldX) => worldX + Math.round(x - worldX);
    function location([worldX, worldY], size) {
        return [(worldX - x) * size + width / 2, (worldY - y) * size + height / 2];
    }
    function constrainView() {
        zoom = clamp(zoom, minZoom, 22);
        const half = Math.min(0.5, height / (2 * worldSize()));
        y = clamp(y, half, 1 - half);
        x -= Math.floor(x);
    }
    function fit() {
        const [west, south] = project(model.bounds[0]);
        const [east, north] = project(model.bounds[1]);
        const padding = Math.min(96, Math.floor(Math.min(width, height) / 3));
        const canvasRect = canvas.getBoundingClientRect();
        const topInset = Math.max(padding / 2, controls.tools.getBoundingClientRect().bottom - canvasRect.top + 10);
        const bottomInset = Math.max(padding / 2, canvasRect.bottom - controls.footer.getBoundingClientRect().top + 8);
        const availableHeight = Math.max(height - topInset - bottomInset, height / 4);
        const scale = Math.min((width - padding) / Math.max(east - west, 1e-8),
            availableHeight / Math.max(south - north, 1e-8));
        zoom = clamp(Math.log2(scale / 512), minZoom, 17);
        x = (west + east) / 2;
        y = (south + north) / 2 - (topInset - bottomInset) / (2 * worldSize());
        constrainView();
        invalidate();
    }
    function pan(dx, dy) {
        x += dx / worldSize();
        y += dy / worldSize();
        constrainView();
        invalidate();
    }
    function changeZoom(amount, px = width / 2, py = height / 2) {
        const previous = worldSize();
        zoom = clamp(zoom + amount, minZoom, 22);
        const shift = 1 / previous - 1 / worldSize();
        x += (px - width / 2) * shift;
        y += (py - height / 2) * shift;
        constrainView();
        invalidate();
    }

    function draw() {
        frame = undefined;
        if (!width || !height) return;
        basemap.sync(view());
        const ratio = devicePixelRatio || 1;
        const pixelWidth = Math.round(width * ratio), pixelHeight = Math.round(height * ratio);
        if (canvas.width !== pixelWidth || canvas.height !== pixelHeight) {
            canvas.width = pixelWidth;
            canvas.height = pixelHeight;
        }
        ctx.setTransform(pixelWidth / width, 0, 0, pixelHeight / height, 0, 0);
        ctx.clearRect(0, 0, width, height);
        const size = worldSize();
        // Draw every screen-visible world copy, including both sides of a seam.
        function copies(west, east, callback) {
            const half = (width / 2 + 12) / size;
            for (let offset = Math.ceil(x - half - east); offset <= x + half - west; offset++) {
                callback(offset);
            }
        }
        if (coverageToggle.checked) {
            ctx.globalAlpha = Number(coverageOpacity.value) / 100;
            if (coverage) {
                const { west, east, north, bands } = coverage;
                copies(west, east, (offset) => {
                    ctx.save();
                    ctx.translate(...location([west + offset, north], size));
                    ctx.scale(size, size);
                    for (const { fill, path } of bands.values()) {
                        ctx.fillStyle = fill;
                        ctx.fill(path);
                    }
                    ctx.restore();
                });
            }
            for (const { image, northwest, southeast } of rasters) {
                if (!image.naturalWidth) continue;
                const [west, north] = northwest;
                const [east, south] = southeast;
                copies(west, east, (offset) => {
                    const [left, top] = location([west + offset, north], size);
                    ctx.drawImage(image, left, top, (east - west) * size, (south - north) * size);
                });
            }
            ctx.globalAlpha = 1;
        }

        visibleLines = [];
        if (linkToggle.checked) {
            ctx.lineCap = 'round';
            for (const { pair, points: [[a, b], [c, d]] } of features.lines) {
                copies(Math.min(a, c), Math.max(a, c), (offset) => {
                    const [x0, y0] = location([a + offset, b], size);
                    const [x1, y1] = location([c + offset, d], size);
                    if (Math.min(y0, y1) > height + 12 || Math.max(y0, y1) < -12) return;
                    visibleLines.push({ pair, x0, y0, x1, y1 });
                });
            }
            const drawLine = ({ pair, x0, y0, x1, y1 }) => {
                const active = selected?.value === pair;
                ctx.beginPath();
                ctx.moveTo(x0, y0);
                ctx.lineTo(x1, y1);
                ctx.lineWidth = active ? 7 : 4;
                ctx.strokeStyle = '#fcffff';
                ctx.stroke();
                ctx.lineWidth = active ? 4 : 2;
                ctx.strokeStyle = active ? '#a34f09' : '#0a6a60';
                ctx.stroke();
            };
            visibleLines.filter((line) => line.pair !== selected?.value).forEach(drawLine);
            visibleLines.filter((line) => line.pair === selected?.value).forEach(drawLine);
        }

        visibleSites = [];
        if (siteToggle.checked) {
            for (const { site, point: [worldX, worldY] } of features.sites) {
                copies(worldX, worldX, (offset) => {
                    const [px, py] = location([worldX + offset, worldY], size);
                    if (py < -12 || py > height + 12) return;
                    visibleSites.push({ site, px, py });
                });
            }
            const drawSite = ({ site, px, py }) => {
                const active = selected?.value === site;
                const radius = active ? 8 : 5.5;
                ctx.beginPath();
                if (site.kind.toLowerCase() === 'marker') ctx.rect(px - radius, py - radius, radius * 2, radius * 2);
                else ctx.arc(px, py, radius, 0, 2 * Math.PI);
                ctx.fillStyle = active ? '#a34f09' : site.enabled ? '#0a6a60' : '#647174';
                ctx.fill();
                ctx.strokeStyle = '#fcffff';
                ctx.lineWidth = 2;
                ctx.stroke();
            };
            visibleSites.filter((item) => item.site !== selected?.value).forEach(drawSite);
            visibleSites.filter((item) => item.site === selected?.value).forEach(drawSite);
        }
    }

    function invalidate() {
        if (frame === undefined) frame = requestAnimationFrame(draw);
    }
    function hit(px, py) {
        let nearest = 13, match;
        for (const { site, px: sx, py: sy } of siteToggle.checked ? visibleSites : []) {
            const distance = Math.hypot(sx - px, sy - py);
            if (distance < nearest) {
                nearest = distance;
                match = { type: 'site', value: site };
            }
        }
        if (match) return match;
        nearest = 9;
        for (const { pair, x0, y0, x1, y1 } of linkToggle.checked ? visibleLines : []) {
            const distance = distanceToLine(px, py, x0, y0, x1, y1);
            if (distance < nearest) {
                nearest = distance;
                match = { type: 'link', value: pair };
            }
        }
        return match;
    }
    function showHover(at) {
        const item = hit(...at);
        hover.hidden = !item;
        canvas.classList.toggle('pointing', Boolean(item));
        if (item) {
            hover.textContent = describe(item);
            const left = clamp(at[0] + 14, 4, width - hover.offsetWidth - 4);
            const top = clamp(at[1] + 14, 4, height - hover.offsetHeight - 4);
            hover.style.transform = 'translate(' + left + 'px, ' + top + 'px)';
        }
    }
    function emphasize(item, reveal) {
        selected = item;
        if (item && reveal) {
            const worldPoint = project(item.type === 'site' ? item.value.position : item.value.lines[0][0]);
            worldPoint[0] = wrap(worldPoint[0]);
            const [screenX, screenY] = location(worldPoint, worldSize());
            if (screenX < 20 || screenX > width - 20 || screenY < 20 || screenY > height - 20) {
                [x, y] = worldPoint;
                constrainView();
            }
        }
        invalidate();
    }

    function pointerPosition(event) {
        const rect = canvas.getBoundingClientRect();
        return [event.clientX - rect.left, event.clientY - rect.top];
    }
    const midpoint = (a, b) => [(a[0] + b[0]) / 2, (a[1] + b[1]) / 2];
    canvas.addEventListener('pointerdown', (event) => {
        if (event.button !== 0 || pointers.size >= 2) return;
        const point = pointerPosition(event);
        if (pointers.size === 0) {
            dragStart = point;
            moved = false;
        } else {
            moved = true;
        }
        pointers.set(event.pointerId, point);
        canvas.setPointerCapture(event.pointerId);
        hover.hidden = true;
    });
    canvas.addEventListener('pointermove', (event) => {
        const point = pointerPosition(event);
        const previous = pointers.get(event.pointerId);
        if (!previous) {
            if (!pointers.size) showHover(point);
            return;
        }
        const [px, py] = point;
        if (!moved && Math.hypot(px - dragStart[0], py - dragStart[1]) <= 4) return;
        moved = true;
        canvas.classList.add('dragging');
        if (pointers.size === 2) {
            const other = [...pointers.entries()].find(([id]) => id !== event.pointerId)[1];
            const anchor = midpoint(previous, other);
            const now = midpoint(point, other);
            const initialDistance = Math.hypot(other[0] - previous[0], other[1] - previous[1]);
            const finalDistance = Math.hypot(other[0] - px, other[1] - py);
            if (initialDistance > 0 && finalDistance > 0) changeZoom(Math.log2(finalDistance / initialDistance), ...anchor);
            pan(anchor[0] - now[0], anchor[1] - now[1]);
        } else {
            pan(previous[0] - px, previous[1] - py);
        }
        pointers.set(event.pointerId, point);
    });
    function endPointer(event) {
        if (!pointers.delete(event.pointerId) || pointers.size) return;
        canvas.classList.remove('dragging');
        if (event.type === 'pointerup' && !moved) {
            if (frame !== undefined) {
                cancelAnimationFrame(frame);
                draw();
            }
            select(hit(...pointerPosition(event)), false);
        }
    }
    canvas.addEventListener('pointerup', endPointer);
    canvas.addEventListener('pointercancel', endPointer);
    canvas.addEventListener('lostpointercapture', endPointer);
    canvas.addEventListener('pointerleave', () => {
        hover.hidden = true;
        canvas.classList.remove('pointing');
    });
    canvas.addEventListener('wheel', (event) => {
        event.preventDefault();
        hover.hidden = true;
        const multiplier = event.deltaMode === 1 ? 16 : event.deltaMode === 2 ? height : 1;
        changeZoom(clamp(-event.deltaY * multiplier / 240, -2, 2), ...pointerPosition(event));
    }, { passive: false });
    canvas.addEventListener('keydown', (event) => {
        const actions = {
            ArrowLeft: () => pan(-70, 0),
            ArrowRight: () => pan(70, 0),
            ArrowUp: () => pan(0, -70),
            ArrowDown: () => pan(0, 70),
            '+': () => changeZoom(1),
            '=': () => changeZoom(1),
            '-': () => changeZoom(-1),
            Home: fit,
            Escape: () => select(undefined, false),
        };
        if (!Object.hasOwn(actions, event.key)) return;
        event.preventDefault();
        actions[event.key]();
    });
    controls.zoomIn.addEventListener('click', () => changeZoom(1));
    controls.zoomOut.addEventListener('click', () => changeZoom(-1));
    controls.reset.addEventListener('click', fit);
    for (const input of [coverageToggle, coverageOpacity, siteToggle, linkToggle]) {
        input.addEventListener('input', invalidate);
    }
    basemapToggle.addEventListener('input', () => basemap.setEnabled(basemapToggle.checked, view()));
    new ResizeObserver(() => {
        const initial = width === 0 || height === 0;
        ({ width, height } = canvas.getBoundingClientRect());
        if (!width || !height) return;
        if (initial) {
            fit();
            basemap.setEnabled(basemapToggle.checked, view());
        } else {
            constrainView();
            invalidate();
        }
    }).observe(canvas);
    return { emphasize, setCoverage };
}
