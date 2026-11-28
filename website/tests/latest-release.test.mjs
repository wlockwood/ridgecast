import { test } from 'node:test';
import assert from 'node:assert/strict';
import { latestRelease } from '../scripts/lib/latest-release.mjs';

test('accepts a public stable GitHub release and returns its verified link', () => {
  const release = {tag_name:'v1.2.3', draft:false, prerelease:false, html_url:'https://github.com/wlockwood/ridgecast/releases/tag/v1.2.3'};
  assert.deepEqual(latestRelease(JSON.stringify(release)), {tag:'v1.2.3', url:release.html_url});
});
test('rejects drafts, prereleases, malformed tags and foreign links', () => {
  const base = {tag_name:'v1.2.3', draft:false, prerelease:false, html_url:'https://github.com/wlockwood/ridgecast/releases/tag/v1.2.3'};
  for (const change of [{draft:true},{prerelease:true},{tag_name:'../x'},{html_url:'https://evil.example/'}]) assert.throws(() => latestRelease(JSON.stringify({...base,...change})));
  assert.throws(() => latestRelease('not json'));
});
test('local builds can omit release data', () => assert.equal(latestRelease(''), null));
