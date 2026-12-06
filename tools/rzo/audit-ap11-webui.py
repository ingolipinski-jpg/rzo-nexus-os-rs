#!/usr/bin/env python3
"""Check the actual compressed Angular dist before the ESP-IDF SPIFFS build."""
from pathlib import Path
import gzip, json, re

root = Path(__file__).resolve().parents[2] / 'main/http_server/axe-os'
dist = root / 'dist/axe-os'
assert dist.is_dir(), 'Missing WebUI build'
index = gzip.decompress((dist / 'index.html.gz').read_bytes()).decode()
for url in re.findall(r'(?:src|href)=["\']([^"\']+\.(?:js|css))["\']', index):
    if '://' not in url:
        assert (dist / (url.lstrip('./') + '.gz')).is_file(), f'Unpacked asset missing: {url}'
bundles = list(dist.glob('*.js.gz'))
assert bundles, 'No JS bundles'
js = '\n'.join(gzip.decompress(p.read_bytes()).decode('utf-8') for p in bundles)
# Minifiers may use either JavaScript hexadecimal or Unicode escapes.
# Decode only those escape forms; do not alter case or skip any marker.
js = re.sub(r'\\(?:x([0-9a-fA-F]{2})|u([0-9a-fA-F]{4}))',
            lambda m: chr(int(m.group(1) or m.group(2), 16)), js)
for marker in (b'RZO Nexus OS', b'/pages/rzo', b'/api/v2/identify', b'SETTINGS_UNCONFIRMED', b'RZO-Diagnose', b'RZO Diagnostics', 'Geschätzte Leistungsaufnahme'.encode()):
    assert marker.decode('utf-8') in js, f'Bundle marker missing: {marker!r}'
for lang in ('de', 'en'):
    source = json.loads((root / f'src/assets/i18n/{lang}.json').read_text())
    packed = json.loads(gzip.decompress((dist / f'assets/i18n/{lang}.json.gz').read_bytes()))
    assert source == packed, f'Stale translation asset: {lang}'
    assert all(k in source['RZO'] for k in ('DIAGNOSTICS','RAIL_VOLTAGE','SETTINGS_LOAD_ERROR','SETTINGS_ACCEPTED','SETTINGS_BUSY','SETTINGS_UNCONFIRMED'))
print('AP11.6 WebUI asset and language checks passed')
print('Compressed files:', len(list(dist.rglob('*.gz'))))
print('Total dist bytes:', sum(p.stat().st_size for p in dist.rglob('*') if p.is_file()))
