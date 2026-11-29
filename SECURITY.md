# Security policy

RidgeCast includes the desktop application, the local `ridgecast-mcp`
server, and a viewer embedded in exported HTML maps. Security reports about
imported or downloaded data, file or network access, disclosure, and update
verification are welcome.

## Reporting a vulnerability

On the [RidgeCast security page](https://github.com/wlockwood/ridgecast/security),
choose **Report a vulnerability** if that option is available. GitHub explains
the [private reporting process](https://docs.github.com/en/code-security/how-tos/report-and-fix-vulnerabilities/report-privately).
If the form is unavailable, use a private contact published by the maintainer
or open an issue asking for a private channel. Keep vulnerability details out
of public issues.

Include:

- the affected component and version or commit, using `--version` for the desktop or MCP executable
- operating system and architecture
- reproduction steps or a minimal, redacted input
- expected and observed behavior
- potential impact

Remove real FCC licensee addresses, private network data, API keys, signing
secrets, and other sensitive values before sharing a report.

## Data and access

- **Desktop and caches.** Project files, recovery snapshots, and caches use
  local storage and operating-system permissions. Anyone with access to the
  same account can usually read those files. FCC ULS records may include
  mailing addresses. Online requests can reveal map locations or geocoding
  queries to the selected providers. **Work Offline** prevents new app
  requests. [Data sources and caches](docs/reference/data-sources-and-caches.md)
- **MCP.** The local server communicates over stdin and stdout and runs as
  the account that started it. Use `--allow-dir` to limit paths passed to tools
  to the project folders the client needs, and load configuration from a
  trusted `--workspace`. Start it with `--offline` to lock downloads off for
  the process. [MCP setup](docs/how-to/drive-ridgecast-from-an-ai-assistant.md)
- **Shared maps.** HTML exports and geojson.io links can expose the selected
  sites, RF settings, and results to recipients. A reader's browser can
  contact map providers independently of the desktop's offline setting. The
  optional Google Maps preview includes the API key and signed image URL.
  RidgeCast keeps the URL signing secret out of the export.
  [Interactive map guide](docs/how-to/share-an-interactive-map.md) · [GIS export guide](docs/how-to/import-overlays-and-export-gis.md)
- **Online networks.** An invitation grants access to the uploaded site
  data. Anyone holding it can use or forward it. Edit links can create,
  change, or delete nodes. Cloudflare and the host operator can access the
  stored data. A `.ridgecast-online` working file stores site data, unsynced
  edits, and its admin or invitation credential in plain text. Keep the file
  private. Anyone who has it can use the access granted by that credential.
  RidgeCast saves host-wide publisher tokens in the user's OS credential
  store when available, scoped to the exact HTTPS origin. It keeps those
  tokens out of network files. Revocation stops future
  requests and leaves downloaded data available offline.
  The Windows browser shortcut opens RidgeCast's invitation form using a
  fixed action. Copy the invitation separately and confirm the exact host
  in RidgeCast before connecting. The copied link grants its listed access.
  Review selected site changes, field values, and deletions before sending
  an import or resolving a conflict.
  [Online networks](docs/how-to/share-an-online-network.md)
- **Windows updates.** A release check requires an explicit request. In-app
  installation requires a trusted key pinned into the build and a matching
  signed manifest and download digest.
  [Update checks and recovery](docs/how-to/install-and-run.md#requested-update-checks)

See the [threat model](docs/security/THREAT_MODEL.md) for the project's recorded
security assessment.
