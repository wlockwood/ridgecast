const blank = {
  version: 8,
  sources: {},
  layers: [{ id: 'background', type: 'background', paint: { 'background-color': '#f2f2ee' } }],
};
let selected = 0;
let opacity = DATA.opacity;
let loaded = false;
let map;

function addCoverage() {
  if (map.getSource('coverage')) return;
  map.addSource('coverage', { type: 'image', url: DATA.layers[selected].url, coordinates: DATA.corners });
  map.addLayer({
    id: 'coverage',
    type: 'raster',
    source: 'coverage',
    paint: { 'raster-opacity': opacity, 'raster-resampling': 'nearest' },
  });
  map.addSource('links', {
    type: 'geojson',
    data: { type: 'Feature', geometry: { type: 'MultiLineString', coordinates: DATA.links } },
  });
  map.addLayer({ id: 'links', type: 'line', source: 'links', paint: { 'line-color': '#1e3ca0', 'line-width': 2 } });
  loaded = true;
}
// The street style is fetched first, so that without a network the map still opens, on a blank background.
const street = DATA.basemap
  ? fetch('https://tiles.openfreemap.org/styles/positron', { signal: AbortSignal.timeout(8000) })
    .then((response) => {
      if (!response.ok) throw new Error('Basemap style unavailable');
      return response.json();
    })
    .catch(() => {
      basemapStatus.textContent = 'Basemap unavailable. Coverage remains visible.';
      return blank;
    })
  : Promise.resolve(blank);

street.then((style) => {
  map = new maplibregl.Map({ container: 'map', style, bounds: DATA.bounds, fitBoundsOptions: { padding: 30 } });
  map.addControl(new maplibregl.NavigationControl(), 'top-right');
  map.addControl(new maplibregl.ScaleControl(), 'bottom-right');
  map.on('style.load', addCoverage);
  for (const site of DATA.sites) {
    const element = document.createElement('div');
    element.className = 'site';
    element.append(document.createElement('b'), Object.assign(document.createElement('span'), { textContent: site.name }));
    new maplibregl.Marker({ element, anchor: 'left', offset: [-7, 0] }).setLngLat([site.lon, site.lat]).addTo(map);
  }
});

const panel = document.getElementById('panel');
const add = (tag, properties) => panel.appendChild(Object.assign(document.createElement(tag), properties));
add('div', { textContent: DATA.subtitle });
const legendTitle = add('h2', {});
const legendRows = add('div', { className: 'legend' });
function updateLegend() {
  legendTitle.textContent = selected === 0 ? 'Coverage legend' : 'Site signal strength';
  legendRows.replaceChildren();
  for (const entry of selected === 0 ? DATA.legend : DATA.siteLegend) {
    const row = document.createElement('div');
    const swatch = document.createElement('i');
    swatch.style.background = entry.color;
    row.append(swatch, entry.label);
    legendRows.append(row);
  }
}
updateLegend();
add('h2', { textContent: 'Coverage opacity' });
add('input', { type: 'range', min: 0, max: 1, step: 0.05, value: opacity, title: 'Coverage opacity' })
  .addEventListener('input', (event) => {
    opacity = Number(event.target.value);
    if (loaded) map.setPaintProperty('coverage', 'raster-opacity', opacity);
  });
if (DATA.layers.length > 1) {
  add('h2', { textContent: 'Coverage layer', id: 'coverage-layer-label' });
  const layerSelect = add('select', {});
  layerSelect.setAttribute('aria-labelledby', 'coverage-layer-label');
  DATA.layers.forEach((layer, index) => {
    layerSelect.add(new Option(layer.name, String(index)));
  });
  layerSelect.addEventListener('change', () => {
    selected = Number(layerSelect.value);
    updateLegend();
    if (loaded) map.getSource('coverage').updateImage({ url: DATA.layers[selected].url, coordinates: DATA.corners });
  });
}
const basemapStatus = add('div', { className: 'basemap-status' });
basemapStatus.setAttribute('role', 'status');
