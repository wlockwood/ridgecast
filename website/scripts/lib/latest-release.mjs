export function latestRelease(raw) {
  if (!raw) return null;
  const data = JSON.parse(raw);
  if (data.draft !== false || data.prerelease !== false ||
      typeof data.tag_name !== 'string' || !/^v\d+\.\d+\.\d+$/.test(data.tag_name) ||
      data.html_url !== `https://github.com/wlockwood/ridgecast/releases/tag/${data.tag_name}`) {
    throw new Error('Invalid latest stable RidgeCast release');
  }
  return { tag: data.tag_name, url: data.html_url };
}
