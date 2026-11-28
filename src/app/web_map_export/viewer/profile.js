function profileChart(profile) {
    const samples = profile.distance_m;
    if (!samples?.length || samples.length < 2) return element('p', 'Terrain samples unavailable.');
    const plot = document.createElement('figure');
    plot.className = 'chart';
    const canvas = document.createElement('canvas');
    canvas.id = 'profile-chart';
    canvas.setAttribute('role', 'img');
    canvas.setAttribute('aria-label', 'Link profile showing terrain, clutter, antenna endpoints, direct ray and the 60% first Fresnel clearance boundary over distance.');
    canvas.setAttribute('aria-describedby', 'profile-summary');
    const legend = document.createElement('ul');
    legend.className = 'chart-legend';
    const series = [
        ['Terrain', '#526753'],
        ['Clutter', '#a37955'],
        ['Direct ray', '#00796b'],
        ['60% Fresnel boundary', '#22609b'],
        ['Antenna endpoints', '#a34f09'],
    ];
    for (const [label, color] of series) {
        const item = document.createElement('li');
        const swatch = document.createElement('i');
        swatch.className = 'swatch';
        swatch.style.background = color;
        item.append(swatch, document.createTextNode(label));
        legend.append(item);
    }
    const lowest = Math.min(...profile.terrain_m);
    const highest = Math.max(...profile.terrain_m);
    const clearance = Math.min(...profile.fresnel_60_lower_m.map((boundary, i) => boundary - profile.surface_m[i]));
    const dataSummary = element('figcaption');
    dataSummary.id = 'profile-summary';
    dataSummary.append(element('p', 'Drawn terrain elevation ' + measure(lowest, 'm') + ' to ' + measure(highest, 'm') +
        ' · Minimum clearance to the 60% boundary ' + measure(clearance, 'm')));
    if (typeof profile.direct_ray_clear === 'boolean') {
        dataSummary.append(element('p', profile.direct_ray_clear ? 'Direct ray is clear.' : 'Terrain or clutter obstructs the direct ray.'));
    }
    if (profile.provenance) dataSummary.append(element('p', profile.provenance));
    if (Number.isFinite(profile.prepared_unix_seconds)) {
        const preparedAt = new Date(profile.prepared_unix_seconds * 1000);
        if (Number.isFinite(preparedAt.getTime())) {
            const timestamp = element('time', preparedAt.toISOString().slice(0, 19).replace('T', ' ') + ' UTC');
            timestamp.dateTime = preparedAt.toISOString();
            const info = element('p');
            info.append('Prepared ', timestamp);
            if (Number.isFinite(profile.preparation_ms)) info.append(' · ' + measure(profile.preparation_ms / 1000, 's', 2));
            dataSummary.append(info);
        }
    }
    plot.append(canvas, legend, dataSummary);

    function draw() {
        const bounds = canvas.getBoundingClientRect();
        const width = bounds.width, height = bounds.height;
        if (width < 100 || height < 50) return;
        const ratio = devicePixelRatio || 1;
        canvas.width = Math.round(width * ratio);
        canvas.height = Math.round(height * ratio);
        const ctx = canvas.getContext('2d');
        ctx.scale(canvas.width / width, canvas.height / height);
        const span = samples.at(-1);
        const padding = { left: 48, right: 14, top: 10, bottom: 37 };
        const plotWidth = width - padding.left - padding.right;
        const plotHeight = height - padding.top - padding.bottom;
        const [terrain, surface, ray, lower, upper, clearanceBoundary] = [
            profile.terrain_m, profile.surface_m, profile.ray_m,
            profile.fresnel_lower_m, profile.fresnel_upper_m, profile.fresnel_60_lower_m,
        ];
        const minHeight = Math.min(...terrain, ...surface, ...lower, ...ray, ...clearanceBoundary);
        const maxHeight = Math.max(...terrain, ...surface, ...upper, ...ray, ...clearanceBoundary);
        const yPadding = Math.max(2, (maxHeight - minHeight) * 0.06);
        const bottom = minHeight - yPadding, top = maxHeight + yPadding;
        const horizontal = (dist) => padding.left + dist / (span || 1) * plotWidth;
        const vertical = (altitude) => padding.top + (top - altitude) / (top - bottom) * plotHeight;
        const plotBottom = padding.top + plotHeight;
        const plotRight = padding.left + plotWidth;
        ctx.font = '11px system-ui, sans-serif';
        ctx.textBaseline = 'middle';
        for (let step = 0; step <= 3; step++) {
            const alt = bottom + (top - bottom) * step / 3;
            const y = vertical(alt);
            ctx.strokeStyle = '#dce5e1';
            ctx.beginPath();
            ctx.moveTo(padding.left, y);
            ctx.lineTo(plotRight, y);
            ctx.stroke();
            ctx.fillStyle = '#384f50';
            ctx.textAlign = 'right';
            ctx.fillText(alt.toFixed(0), padding.left - 5, y);
        }
        ctx.textAlign = 'center';
        for (let step = 0; step <= 3; step++) {
            const dist = span * step / 3;
            const x = horizontal(dist);
            ctx.strokeStyle = '#dce5e1';
            ctx.beginPath();
            ctx.moveTo(x, padding.top);
            ctx.lineTo(x, plotBottom);
            ctx.stroke();
            ctx.fillStyle = '#384f50';
            ctx.fillText((span >= 1000 ? dist / 1000 : dist).toFixed(span >= 1000 ? 1 : 0), x, plotBottom + 12);
        }
        ctx.fillText('Distance from first site (' + (span >= 1000 ? 'km' : 'm') + ')', padding.left + plotWidth / 2, height - 5);
        ctx.save();
        ctx.translate(8, padding.top + plotHeight / 2);
        ctx.rotate(-Math.PI / 2);
        ctx.fillText('Drawn elevation (m)', 0, 0);
        ctx.restore();
        function trace(values) {
            ctx.moveTo(horizontal(samples[0]), vertical(values[0]));
            for (let i = 1; i < values.length; i++) ctx.lineTo(horizontal(samples[i]), vertical(values[i]));
        }
        function fillBetween(uppers, lowers, color) {
            ctx.beginPath();
            trace(uppers);
            for (let i = lowers.length - 1; i >= 0; i--) ctx.lineTo(horizontal(samples[i]), vertical(lowers[i]));
            ctx.closePath();
            ctx.fillStyle = color;
            ctx.fill();
        }
        function stroke(values, color, dashed = false) {
            ctx.beginPath();
            trace(values);
            ctx.setLineDash(dashed ? [4, 3] : []);
            ctx.strokeStyle = color;
            ctx.lineWidth = 1.5;
            ctx.stroke();
        }
        fillBetween(upper, lower, '#dcedf8a0');
        fillBetween(terrain, terrain.map(() => bottom), '#dbe3d4');
        fillBetween(surface, terrain, '#c3a18186');
        stroke(terrain, series[0][1]);
        stroke(surface, series[1][1]);
        stroke(ray, series[2][1]);
        stroke(clearanceBoundary, series[3][1], true);
        ctx.fillStyle = series[4][1];
        for (const i of [0, samples.length - 1]) {
            ctx.beginPath();
            ctx.arc(horizontal(samples[i]), vertical(ray[i]), 3.5, 0, 2 * Math.PI);
            ctx.fill();
        }
    }
    // The panel reflows with window size and with the space occupied by other details.
    const resize = new ResizeObserver(draw);
    resize.observe(canvas);
    return { plot, disconnect: () => resize.disconnect() };
}
