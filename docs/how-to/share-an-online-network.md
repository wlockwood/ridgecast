# Share an online network

An online network lets people open the same set of sites in RidgeCast. A
publisher uses a token that can manage every network on the host. A
publisher or network administrator issues links
that guests can open without an account. Each computer calculates its own
links and coverage with its terrain, clutter, and propagation settings.

## Open a link

1. In Basic or Advanced, choose **File → Open Shared Network…**.
2. Paste the whole invitation. RidgeCast hides the link in the entry box and
   shows the host underneath. Check that this is the host you expect, then
   choose **Open Network**.
3. Look at the status below the map. **Can view** lets you inspect sites and
   run local calculations. **Can edit** also allows you to add, change, and
   delete shared sites. Keep the link somewhere private if you will reopen the
   network after quitting RidgeCast.

If you click the link in a browser, the host shows a page explaining how to
open it in RidgeCast. Copy the entire original invitation from the message
and paste it into RidgeCast, including the part after `#`.

Use **File → Refresh Shared Network** to load changes made by other people.
RidgeCast asks what to do with any unsaved work before it replaces the open
data. To keep an independent editable file, choose **File → Save Local
Copy…**. You can open that file even if the host is offline or the link has
expired. Changes to the copy stay in the copy.

## Edit and save

Open an edit link and edit the nodes in the usual way. Choose **File → Save
Online** or press **Ctrl+S** (**Command+S** on macOS). Wait for
**Saved online** in the status area. Undo and redo apply to the current
unsaved editing session. A confirmed save starts a fresh session.

Edits to different existing nodes can save independently. If another editor
changed or deleted the same node first, RidgeCast keeps your work open and
reports a conflict. Choose **File → Save Local Copy…**, select a separate
file, and wait for **Local copy saved**. Confirm the destination exists
without reopening the copy. Choose **File → Refresh Shared Network** and
select **Discard Changes** when ready to replace the open draft. Compare and
reapply your intended edits to the refreshed network. When RidgeCast can
check the latest records, the message identifies which sites conflicted.
If two editors added sites with the same ID, add your site again after
refreshing.

Choosing **Save Local Copy…** from **Unsaved Network Changes** cancels
the pending switch or refresh. Start it again after the copy is saved.
Keep a local copy to preserve changes to local coverage settings or
overlays across sessions. **Save Online** uploads shared edits. If you
have both kinds of changes, RidgeCast asks again about the local changes
before continuing.

The network administrator and publisher can change the shared frequency,
system definitions, and group definitions. Before deleting a radio system,
reassign the sites that use it.
Editors can apply existing systems and groups to sites. File
merges and bulk imports that can create catalogs are available in local
networks. For a large initial import, set up the sites locally before
publishing.

If a response is lost, RidgeCast can retry the same save. A message saying
the save may have reached the host means its outcome is still unknown.
Use **Save Online** again to check it. If the retry window has expired,
save a local copy and refresh before attempting the changes again.

If RidgeCast closes unexpectedly, the recovery dialog lists the online draft
as **Untitled network**. Restoring it opens a local draft. Save it as a file
to keep those edits.

## Create an empty online network

You need a RidgeCast-compatible HTTPS host and its publisher token.
Follow [Host an online network on Cloudflare](host-an-online-network.md) to
set up or upgrade the host.

1. In Basic or Advanced, choose **File → New Online Network…**. Give the
   network a name and enter the HTTPS host and publisher token. Verify the
   host shown in the form. RidgeCast can reuse a publisher session for that
   exact host while the app is open.
2. Choose **Save Admin File…** and select a private location for the
   `.ridgecast-online` file. **Anyone with this file can administer this
   network. Keep it private. Use view or edit links to share the network.**
   The file stores the admin key in plain text. Keep it and any backups
   in storage accessible only to the intended administrators.
3. Resolve any unsaved changes in the current document when prompted.
   RidgeCast saves the admin file before asking the host to create the
   network. When the status below the map reads **Online · Administrator**,
   add sites and choose **Save Online**. Wait for **Saved online** before
   closing the network.

To return as administrator, choose **File → Open Network…**, select the
admin file, verify the displayed HTTPS host, and choose **Connect**. A copy
of the admin file grants the same access from another computer. Use
**File → Save Local Copy…** when you want a standalone network file
without credentials. RidgeCast waits for you to explicitly reopen an admin
file after restart.

If the file is lost or someone else may have copied it, contact the host
operator. They can [disable access from that file](host-an-online-network.md#disable-access-from-a-lost-or-exposed-admin-file)
and help review the network's invitations and sites.

If creation is interrupted, reopen the saved admin file and choose
**Connect**. RidgeCast first checks whether the network already exists.
If prompted, enter the host publisher token and choose **Retry Creation**
to resume with the same admin file. If RidgeCast asks for a host upgrade,
have the host operator update the Worker before retrying.

## Publish an existing local network

Use the publisher token to put a copy of an existing project on the host.

1. Open the local network and choose **File → Publish Shared Copy…**. Enter
   the host, publisher token and a name for the shared network. RidgeCast
   can reuse the publisher token for the same host until you close the app.
2. Review the data described in the dialog. The copy includes exact
   coordinates, hidden or disabled nodes, radio profiles, and groups. The
   custom field review shows the number of sites that have each listed field.
   Select only fields every recipient may read. Leave contact information and access
   notes unchecked unless you intend to share them. Terrain,
   calculated links, coverage results and overlays stay on the local computer.
   The hosting provider and operator can access the shared data.
3. Choose **Publish**. Your local project stays open. Select the new network
   in **Published Networks** to open it as the publisher.

To return as the publisher, open **File → Manage Published Networks…**.
Connect to the host with the publisher token if prompted and select the network.

## Create or revoke invitations

1. Open the network as an administrator or publisher. Choose
   **File → Manage Invitations…**.
2. Choose **View** or **Edit**, set the lifetime, and optionally enter a
   name to identify the recipient or purpose. RidgeCast assigns a name
   that includes the role and an invitation ID if you leave the field blank.
3. Choose **Create Invitation**, then **Copy New Link**. RidgeCast asks
   before closing if you have yet to copy the link. If you choose
   **Close Without Copying**, the invitation stays active and is listed
   for revocation. Copying the full link is available only in the session
   where you create it. Share it only with the intended recipient. Anyone
   who gets the link can use or forward it.
   Tell the recipient the expected hostname through a channel they trust.

Choose **Refresh Invitations** to reload the list of active invitations,
their access, and when they expire. To end access for one link, select
**Revoke** on its row and choose **Confirm Revoke**. The link fails on its
next request. Other invitations and the admin file keep their access.
People can still use local copies they have already saved.

**Unpublish…** removes the online network and ends access for its admin
file and all of its invitations. RidgeCast offers to save the open network
as a local file during confirmation and after unpublishing.

### Limits for shared networks

A shared network can contain up to 1,000 sites, 256 radio systems and 256
groups. Its frequency must be between 1 and 6,000 MHz. Each site can use
up to 32 KiB of stored data, and the network has 1 MiB total for sites,
radio systems and groups. Large measured antenna patterns and long custom
notes count toward those limits. If publishing fails for size, reduce the
data included with the sites or publish a smaller set of sites.

## When a shared network is unavailable

When offline, you can keep using a network that is already open and save a
local copy. Turn off **Settings → Work Offline** and choose **File → Refresh
Shared Network** to reconnect. Opening, refreshing, publishing, and shared
saving require a connection. If an invitation expires or is revoked, ask
the person who sent it for a replacement. Use **Save Local Copy…**
to keep pending work, then use **Paste New Link…** to reconnect.
For host outages or persistent errors, ask the person who supplied the link.
RidgeCast connects directly over HTTPS. On a workplace or school network
that requires an HTTPS proxy, contact the network administrator about
direct access to the host or try a network that allows it.

**Cancel Open** keeps your current network open and discards the requested
load. An HTTPS request already in progress may take up to 30 seconds to
finish. Wait for it to finish before starting another online operation.
