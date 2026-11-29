# RidgeCast online network host

This package serves the RidgeCast online-network API from a Cloudflare Worker
backed by D1. The operator controls the publisher credential. People with a
network invitation can view or edit that network according to the grant. The
database stores the current shared node profiles, RF metadata, and access
grants. RidgeCast calculates coverage locally. Its desktop working file holds
the last confirmed shared data, local workspace, pending edits, and any
unconfirmed sync request. See [Edit, save, and sync](../docs/how-to/share-an-online-network.md#edit-save-and-sync)
for what the user sees offline and when the host reconnects.

## Local verification

Use Node.js 22.12.0 or newer and a platform [supported by Wrangler](https://developers.cloudflare.com/workers/wrangler/install-and-update/).
From this directory, install the pinned dependencies and run the integration
tests. The tests use synthetic data in an isolated Miniflare Worker and D1
database.

```powershell
if (-not (Test-Path -LiteralPath .\wrangler.jsonc)) {
    Copy-Item -LiteralPath .\wrangler.jsonc.example -Destination .\wrangler.jsonc
}
npm ci
npm test
```

To start the local HTTP API, create an ignored `.dev.vars` file alongside
`wrangler.jsonc`. Set these two bindings with synthetic credentials. The
publisher digest is the SHA-256 of the UTF-8 text of its 64-character lowercase
hexadecimal token. The invitation key is a separate 64-character lowercase
hexadecimal value.

```dotenv
RIDGECAST_PUBLISHER_TOKEN_SHA256=<synthetic publisher token digest>
RIDGECAST_INVITE_HMAC_KEY=<separate synthetic invitation key>
```

```powershell
npm run migrate:local
npm run dev
```

Open `http://127.0.0.1:8787/v1/health` and expect
`{"api_version":1,"ready":true}`. Use this loopback endpoint for Worker
checks. The RidgeCast desktop app connects to a live HTTPS host.

## Operator checks

From `online-host/`, run the checks in PowerShell 7.2 or later.

```powershell
./scripts/Test-RidgeCastHost.ps1 -Origin http://127.0.0.1:8787 -ReadinessOnly
./scripts/Test-RidgeCastHost.ps1 -Origin 'https://your-exact-host'
```

The live check reports API readiness first and prompts for the publisher
token separately. The prompt masks the token. A successful publisher check
reports only the network count. The script uses GET requests to the exact
origin displayed, refuses redirects, and exits with a nonzero status if a
requested check fails. Press Enter at the token prompt to skip that check.

Before following manual Cloudflare provisioning or upgrade steps, check the
environment in your working `wrangler.jsonc` file:

```powershell
./scripts/Inspect-CloudflareTarget.ps1 -ConfiguredOnly
./scripts/Inspect-CloudflareTarget.ps1
```

The first command shows the configured account ID, Worker, database name
and UUID, and HTTPS origin. Compare them to your intended target. The
second checks the exact database name and UUID with `wrangler d1 list --json`
using the current Wrangler login and that account. Both default to
`production`. Use `-Environment staging` only if you configured a separate
staging host. Follow the setup guide to create a database or update its
binding if the check reports a missing name or different UUID. [Wrangler D1 commands](https://developers.cloudflare.com/workers/wrangler/commands/d1/#d1-list)

## Live hosting

Follow the [Cloudflare setup guide](../docs/how-to/host-an-online-network.md).
One live Worker and one D1 database are enough to get started.
The local database UUID is reserved for emulation. Replace the environment
placeholders before running a remote migration. Set the exact approved origin
in `RIDGECAST_PUBLIC_ORIGIN` and keep preview URLs disabled. Configure your
production Custom Domain or enable its `workers.dev` route. If you add a
separate staging host later, use its own D1 database, credentials, and address.

Set `RIDGECAST_MAINTENANCE` to `"true"` and deploy to close data routes
before Time Travel. The health route then reports `ready: false`. Follow the
[host recovery procedure](../docs/how-to/host-an-online-network.md#recover-the-live-database)
before reopening. It reconciles reserved network IDs, disables restored admin
credentials and rotates the invitation key. The new key invalidates old guest
links and the previous write epoch. Reissue links after verification.

## API version 1

Send credentials using `Authorization: Bearer <token>`. JSON request bodies
use `Content-Type: application/json`. Network and invite IDs use lowercase
UUIDs. Successful responses use HTTP 200 and data routes use
`Cache-Control: no-store`.

A browser opening a canonical invitation URL receives a private help page.
**Copy invitation link** copies the current full URL on click. **Open in
RidgeCast** sends the fixed `ridgecast://open-shared-network` action to the
Windows installer edition, where invitees paste the link and confirm the
host. The manual instructions work on every platform, including with
JavaScript disabled. The page requests no external resources and the
invitation secret travels in the original HTTPS URL fragment and the
clipboard when the invitee chooses to copy it.

The health endpoint caches successful schema checks for the current Worker
isolate. It reports readiness from the current configuration and a confirmed
schema. Use synthetic API requests to check live database access before
publishing real sites.

| Method and path | Access | Result |
| --- | --- | --- |
| `GET /v1/health` | Public | `{api_version,ready}` |
| `GET /v1/networks` | Publisher | `[{id,title}]` |
| `POST /v1/networks` | Publisher | Publish `{title,data}` and return a snapshot |
| `POST /v1/networks/create` | Publisher | Create an empty network from `{id,title,admin_token}` and return `{}` |
| `GET /v1/networks/{id}` | Publisher, admin, view, edit | Snapshot |
| `GET /v1/networks/{id}/version` | Publisher, admin, view, edit | `{epoch,metadata_revision,revisions}` for comparison with a saved snapshot |
| `POST /v1/networks/{id}/save` | Publisher, admin, edit | Atomic save acknowledgement |
| `DELETE /v1/networks/{id}` | Publisher or admin | Unpublish and return `{}` |
| `GET /v1/networks/{id}/invites` | Publisher or admin | Active invites with `id`, `label`, `access`, `expires_at` in Unix seconds |
| `POST /v1/networks/{id}/invites` | Publisher or admin | Mint `{id,token}` from `{label?,access,days}` |
| `DELETE /v1/networks/{id}/invites/{invite_id}` | Publisher or admin | Revoke and return `{}` |

An admin token is `rcadm_` followed by 64 lowercase hex characters. RidgeCast
generates it and keeps it in the private admin file. D1 stores its digest
and checks access on the addressed network. Identical creation retries keep
the original network and its saved data. Unpublishing reserves the ID and
disables retries for that ID. An omitted or blank invite label gets a default
name so older clients can list it.

A snapshot contains `id`, `title`, `access`, `epoch`, `metadata_revision`,
`next_node_id`, `data`, and `revisions`. Data contains `frequency_mhz`,
`systems` and `groups` as maps keyed by their IDs, and a `nodes` array of
portable flat NodeProfile records. The parallel `revisions` array contains
`{id,revision}` for each node. Local coverage and range-circle controls and
planning provenance stay in RidgeCast.

The version endpoint checks current access and reads those same revisions in
one query without loading the shared settings or site profiles. Older hosts
may respond with HTTP 404 to that endpoint. Clients can use the regular
snapshot during a manual refresh on those hosts.

A save sends `{epoch,request_id,changes,metadata?}`. Changes are
`{kind:"create",node}`, `{kind:"update",revision,node}`, or
`{kind:"delete",id,revision}`. Publisher and admin metadata has `revision`,
`frequency_mhz`, `systems`, and `groups`. The acknowledgement contains
`rows` for created and updated nodes, plus `metadata_revision` and
`next_node_id`. Revisions start at 1. New IDs must be at least the
transaction's initial next ID, no more than 4,096 above it, and below
4,294,967,295, the exhaustion
sentinel. The allocator advances even if a node is later deleted. Initial
publication preserves the publisher's source IDs, including legacy IDs that
leave the published network with no IDs available for new nodes.

Request IDs use decimal Unix seconds, a hyphen, and 32 lowercase hex
characters. They remain acceptable up to 24 hours after that timestamp and up
to five minutes in advance. The desktop records the exact upload in the working
file before sending it and retries with the original credential and body bytes
after an uncertain result. D1 rechecks the
live grant before returning a receipt. A used request ID with different bytes
returns a conflict. A revoked invite cannot retrieve its prior receipt.

Errors contain a fixed `error` code. These include 401 `access_denied`,
403 `forbidden`, 409 `stale_epoch`, `metadata_conflict`, `node_conflict`,
`node_id_conflict`, `invalid_reference`, or `request_conflict`, 413 for a
size or capacity limit, 429 for throttling, and 503 for maintenance or
unavailability. Invalid input or a request ID outside the acceptance window
returns 400. Conflict responses preserve the last committed graph.

## Limits

- Request bodies can be up to 1.5 MiB. Cumulative stored node and metadata
  content has a 1 MiB UTF-8 ceiling. Each node has a 32 KiB JSON ceiling.
- A network can have 1,000 active nodes, 256 groups and 256 system profiles.
  One save can contain up to 1,000 node operations. Frequency ranges from 1 to 6,000 MHz.
- A host can have 128 published networks and 128 active invitations per
  network. Invitations expire after 1 to 365 days. Title and label fields
  accept up to 256 UTF-16 code units.
- A network can have 4,096 unexpired save receipts. Each invitation can use
  up to 256 slots and invitations together can use up to 3,584. Publisher and admin
  operations can use the remaining slots. Empty saves are rejected without a
  receipt. Successful saves and a scheduled cleanup remove expired receipts.
  The sample staging and production bindings allow approximately 120 requests
  per 60 seconds per IP at each Cloudflare location.

The local tests exercise API behavior and database transactions. Use sample
networks on the live host to verify routing, rate limits and resource usage.
Use a separate staging database if you want to rehearse a restore.
