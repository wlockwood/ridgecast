"""Extract only P.372 atmospheric coefficients from pinned ITU-R-HF files.
Source: 82017594a1c6cacfaa7e86954c4ae7b3a5825a3d, software 14.3.
No ionospheric data is packaged. Flat order follows ReadFamDud in Noise.c.
"""
import argparse, hashlib, json, math, pathlib, re, struct
parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument('source', type=pathlib.Path, help='directory containing the pinned COEFF01W.txt through COEFF12W.txt files')
source = parser.parse_args().source
destination = pathlib.Path('assets/radio_noise')
destination.mkdir(parents=True, exist_ok=True)
shapes = [('fakp', (29, 16, 6)), ('fakabp', (2, 6)), ('dud', (5, 12, 5)), ('fam', (14, 12))]
payload = bytearray()
manifest = {'repository': 'https://github.com/ITU-R-Study-Group-3/ITU-R-HF', 'commit': '82017594a1c6cacfaa7e86954c4ae7b3a5825a3d', 'software': 'P372 14.3', 'format': '12 months, each 3264 little-endian float64 values; fakp,fakabp,dud,fam in original flat order', 'source_sha256': {}}
for month in range(1, 13):
    path = source / f'COEFF{month:02d}W.txt'
    raw = path.read_bytes()
    manifest['source_sha256'][path.name] = hashlib.sha256(raw).hexdigest()
    text = raw.decode('ascii')
    for name, shape in shapes:
        marker = name + '(' + ','.join(map(str, shape)) + ')'
        tail = text.split(marker, 1)[1]
        block = re.split(r'\n\s*[A-Za-z][A-Za-z0-9_]*\(', tail, maxsplit=1)[0]
        values = [float(token.replace('D', 'E').replace('d', 'e')) for token in block.split()]
        assert len(values) == math.prod(shape), (month, name, len(values))
        assert all(math.isfinite(value) for value in values)
        payload.extend(struct.pack('<' + 'd'*len(values), *values))
manifest['pack_sha256'] = hashlib.sha256(payload).hexdigest()
(destination / 'itu-p372-14.3-atmospheric.bin').write_bytes(payload)
(destination / 'itu-p372-14.3-manifest.json').write_text(json.dumps(manifest, indent=2)+'\n', encoding='utf8')
print(len(payload), manifest['pack_sha256'])
