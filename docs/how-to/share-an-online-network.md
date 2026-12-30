# Share an online network

An online network lets people open the same set of radio sites in RidgeCast.
The host stores the shared sites and radio settings. RidgeCast keeps a
working file on each computer so people can reopen their work offline.
Each computer calculates its own links and coverage.

Shared radio settings include measured antenna cuts, repeater channels and
access codes, LoRa packet settings and saved system calibration offsets.
Review those values before publishing. The field measurements used to
estimate an offset stay on your computer. Update the host and all editing
clients before sharing these settings. Older hosts may reject the new fields
and older editors may omit them when saving.

## Pick the action that matches your goal

**File → Online Networks…** brings the common actions together. The
individual File menu commands and the usual Open shortcut also work.

| I want to… | Use this RidgeCast action | What I need |
| --- | --- | --- |
| Join someone's network | **File → Open Shared Network…** | Their view or edit link. [Open a link](#open-a-link) |
| Share the sites I already have in a local project | **File → Publish Local Network…** | The host's HTTPS address and publisher token. [Publish an existing local network](#publish-an-existing-local-network) |
| Start with an empty shared network and make a file that can administer it | **File → New Online Network…** | The host's HTTPS address and publisher token, plus a private place for the admin file. [Create an empty online network](#create-an-empty-online-network) |
| Continue work on a shared network I opened before | **File → Recent Networks** or **File → Open Network…** | Its saved working file. [Reopen the working file](#reopen-the-working-file) |

The status below the map shows how you opened the network.

| Status role | What it lets you do |
| --- | --- |
| **Can view** | View shared sites and run calculations on your computer. |
| **Can edit** | Also add, edit, or remove sites and assign existing radio systems and groups. |
| **Administrator** | Manage one network, including its shared settings and invitation links. Anyone holding its private admin file gets this access. |
| **Publisher** | Manage all networks on that host with its publisher token. The account or person running the host can still manage a network that has its own admin file. |

## Publish an existing local network

Use **Publish Local Network** to put a copy of the network you have open
on a host. Your original project stays local. If the host operator
authorized you to publish, use the exact HTTPS address and publisher token
they gave you. The publisher token can manage every network on that host. To set
up your own host, follow [Host an online network on Cloudflare](host-an-online-network.md).

1. In Basic or Advanced, open your local network and choose **File →
   Publish Local Network…**. Enter the host address, publisher token, and
   the name people should see when they open the network. If you've used this
   host before, [reuse its saved token](#reuse-or-replace-a-publisher-token).
2. Review the data described in the dialog. The host receives exact
   coordinates, including hidden or disabled sites, radio profiles, and
   groups. Select only the custom fields that every recipient may read.
   The hosting provider and operator can access the shared data. Terrain,
   calculated links, coverage results, and overlays stay on your computer.
3. Choose how you want to manage the copy.
   - With the host publisher token, choose **Publish**, then **Open
     Published Copy**.
   - To issue a private admin file for this network, check **Create a
     private admin file** in the publish form. Choose **Save Admin File &
     Publish…** and save it privately. RidgeCast saves the file before
     creating the network and uploading the reviewed sites. If interrupted,
     reopen the file to continue. If the host already has changes, RidgeCast
     keeps the saved publication draft and offers **Review Sync Conflict…**.
4. Wait for **Your edits uploaded** and check that the shared sites appear.
   Choose **File → Manage This Network…** to [create a view or edit link](#create-or-revoke-invitations).

Return to the working file through **File → Recent Networks**. You can also
choose **File → Manage Published Networks…**, [connect with the saved
token](#reuse-or-replace-a-publisher-token), and select the network by name.
RidgeCast saves and syncs completed edits to the hosted copy automatically.
Use **File → Refresh Shared Network** to see changes from other people.
Continue sharing updates from the online working file. [Keep one shared network current](#keep-one-shared-network-current)

### Keep one shared network current

The local source project and the published network are separate. Changes
you make in the local source stay in that file. Publishing the source again
creates another online network. Existing links still open the first network.

Use the online working file to change sites while keeping its invitation
links. You can edit one site or use the import and update previews below.
An administrator or publisher can also edit shared radio systems and groups.

### Import a batch of sites or update an existing network

1. Open the online working file. To add new sites, choose **File → Import
   Sites into Shared Network…**. **Edit → Bulk Add Nodes by Coordinates…**
   opens the same preview in an online network. An edit invitation is enough.
   To change existing sites, open as administrator or publisher and choose
   **File → Update from Local Project…**. Connect to the host and let your
   earlier edits finish uploading first.
2. Choose a local RidgeCast JSON or YAML project, choose a CSV or TSV
   file, or paste a table and select **Preview Pasted Table**. For a table,
   use **Name**, **Latitude**, and **Longitude** in decimal degrees. Other
   columns can be shared as custom fields. Table updates change coordinates
   and any selected custom fields. Project updates can also change the site's
   radio settings when they use the same shared systems and groups.
3. Review the sites and the reasons for any skipped entries. RidgeCast
   matches unique names with the same spelling and capitalization and keeps
   the existing site IDs. The add-only preview skips sites already present.
   Expand **Review field changes** before selecting an existing site to
   update. The update preview leaves existing sites and removals unchecked.
   Check a removal only if
   every invitee should lose that site. Check the incoming custom fields
   you want to share. Existing values remain unless you choose to replace
   them with incoming values.
4. Choose **Apply Selected Changes**. RidgeCast saves the changes to your
   working file and uploads them using the saved site revisions. Wait for
   **Your edits uploaded**. A collaborator can refresh the same network
   through their existing invitation to see the result.

Create any needed systems or groups as administrator or publisher before
importing sites that use them. For imports that also change the project
catalog, prepare those changes in a local project before first publishing.

## Reuse or replace a publisher token

After you connect as publisher, publish a network, or create an online
network successfully, RidgeCast saves the token for the exact HTTPS address
you used, including a custom port. The token goes into Windows Credential
Manager, macOS Keychain, or a Linux desktop keyring through `secret-tool`.
It stays with your user account on this computer. RidgeCast remembers the
last host address separately and keeps publisher tokens out of network files.

After restarting, choose **File → Manage Published Networks…**. Check the
host address, leave **Publisher token** blank, and choose **Connect**. You
should see the host's **Published Networks** list. The same blank field
works in **Publish Local Network…** and **New Online Network…**. RidgeCast
can also reconnect when you reopen its original publisher working file.

With a publisher working file open, choose **Reconnect as Publisher…**
below the map when the status requests a token or access ends. RidgeCast
uses the current file's host and returns you to the same working file.
You can leave the token field blank to try the saved token. To replace it,
paste the current token and connect. You can also choose **File → Manage
Published Networks… → Change or Refresh Host…**. RidgeCast replaces the
saved token after the host accepts the new one. If the system credential store is
unavailable, RidgeCast tells you that the token couldn't be saved. You can
still use the token for this session and try again when the store is available.

To remove a token from this computer, exit RidgeCast first. On Windows,
open **Credential Manager → Windows Credentials** and remove the generic
credential named `RidgeCast:OnlinePublisher:` followed by the host address.
On macOS, open **Keychain Access** and remove the **RidgeCast Online
Publisher** entry whose account is the host address.
On Linux, remove the **RidgeCast online network publisher token** entry
for the host in your desktop keyring. Ask the host operator to rotate the
token if it should also stop working on other computers.

## Open a link

1. In Basic or Advanced, choose **File → Open Shared Network…**.
   If offered, choose **Turn Off Work Offline**. Pending downloads and
   uploads elsewhere in RidgeCast may also resume.
2. Paste the whole invitation or choose **Paste Invitation from Clipboard**.
   RidgeCast reads the clipboard once when you choose that button. It hides the link in the entry box and
   shows the host underneath. Compare the full address RidgeCast shows,
   including the port if present, with the address your sender gave you. If
   you have only the link, ask the sender to confirm the host before you choose
   **Open Network**.
3. Look at the status below the map. **Can view** lets you inspect sites and
   run local calculations. **Can edit** also allows you to add, change, and
   delete shared sites. Guests join with the invitation and need no account.

If you click the link in a browser, the host shows how to open it in
RidgeCast. On the standard Windows installation, choose
**Open in RidgeCast** to open the invitation dialog. Use the page's
**Copy invitation link** button or copy the entire original link from the
message, including the part after the number sign. Paste the copied link
into the RidgeCast dialog and verify the displayed host before connecting.
If the browser cannot open the app or copy the link, open RidgeCast and
use **File → Open Shared Network…**.

### Reopen the working file

After the first download, RidgeCast keeps the shared sites, your local
workspace and pending edits in a `.ridgecast-online` working file. Hover
the sync badge below the map to see its path. In **File → Recent Networks**,
opened online files show the network title and your access. Older recent
entries may show a long filename until you reopen them. Hover a menu entry
to see the full path when two entries look alike.

You can also choose **File → Open Network…** and select the file directly.
In either case, check the host and choose **Open Working File**. The last
saved project is available offline. Keep a guest or admin working file
private because it grants the same access as its invitation or admin key.
If you open a publisher working file from a backup or another location, it
opens as a local copy. Use **File → Manage Published Networks…** to open
RidgeCast's connected working file. Export the backup as a local project
if you need to compare it or reapply edits.
Use **File → Export Local Copy…** for a standalone JSON or YAML project
with no connection credentials.

Ordinary working files use version 2. After a host restore, RidgeCast
temporarily writes version 3 when it needs to remember which site IDs
still belong to an unresolved draft or an unconfirmed upload. Use a
current RidgeCast build to reopen that file and finish
[conflict review](#handle-a-sync-conflict). A build that only reads
version 2 cannot open the pending recovery file. Keep the original file
intact. Once those identities are settled and any affected uploads
confirmed, RidgeCast saves the working file as version 2 again.

## Edit, save, and sync

With edit access, hold **Shift** and drag a site with the primary mouse
button. Release it to save the move. To edit its details, double-click the
site to open its **Edit** window. **Unsynced changes** beside **Site
Parameters** shows that a change has yet to reach the host. Choose
**Finish Edit** or close the window. RidgeCast saves completed edits to the working
file and sends them to the host when connected.

The administrator and publisher can change the shared frequency, radio
systems and group definitions. Editors can assign existing systems and
groups to sites. Prepare imports that create systems or groups in a
local network before publishing.

**File → Save Working File** or **Ctrl+S** (**Command+S** on macOS) writes
the open project to its existing file. Sync runs automatically after edits.
Coverage settings and overlays are saved locally. Calculated coverage grids
use the local cache. Closing an online project normally saves the working
file, including local workspace changes made while running coverage.

The status below the map shows what happened.

- **Host data loaded** shows when RidgeCast last loaded the shared sites
  and settings. Hover it to see when the host was last checked.
- **Host has changes · Refresh** appears when a compatible host reports a
  newer version. RidgeCast normally checks about once a minute while this
  network is open and connected. Choose the button to fetch those changes. If it is disabled,
  hover for the reason, finish any open site edits, and let your upload
  finish before refreshing. Older hosts still support **File → Refresh
  Shared Network**.
- **Your edits uploaded** means your completed shared edits have reached the host.
  If an open site editor still shows **Unsynced changes**, close it to
  finish that edit.
  To see edits from other people, choose **File → Refresh Shared Network**.
  RidgeCast fetches them on request. If Refresh is disabled while your edits
  are waiting, close any open site editor, let your edits sync, and try again.
  If the status shows **Sync conflict**, follow the steps below first.
- **Changes to sync** means RidgeCast still has edits to send. Close any
  site editor you are still using. If the status also shows **Offline**,
  turn off **Settings → Work Offline** and restore your connection. The
  working file keeps the edits through a restart.
- **Publisher token needed** means RidgeCast couldn't load a token for
  that host. Choose **Reconnect as Publisher…** below the map. Enter the
  current token or leave the field blank to try the saved token.
- **Edits need attention** means RidgeCast kept the edit locally but could
  not prepare it to send. Read the message next to the status, correct the
  named field or size limit, and finish the edit again.
- **Working file needs attention** means RidgeCast could not write the
  file. Check the message, then try **File → Save Working File**. If another
  copy of RidgeCast has changed the file, use **File → Export Local Copy…**
  to preserve your open draft before reopening the working file.
- **Access ended** means the host refused the working file's credential.
  Publishers can [reconnect with the current token](#reuse-or-replace-a-publisher-token)
  to resume uploads from the same working file. A token change can cause a [sync conflict](#handle-a-sync-conflict)
  if the host accepted your last upload but RidgeCast missed its reply.
  For a guest or admin file, ask the sender or host
  operator for access. If you receive a fresh invitation, it opens its own
  working file. Export the old draft and reapply any edits you need in the
  newly opened network.

## Handle a sync conflict

When two people edit the same site before syncing, the host accepts the
first upload and refuses a later upload that uses the old site data. The
host keeps its current sites. RidgeCast keeps the entire refused upload in
the working file, including edits to unrelated sites. Look for **Affected
sites** near the sync status if RidgeCast was able to identify them. This
can also happen when people add sites offline and get the same site
identifier, or when a host restore makes the file's saved data too old to use.

1. Choose **Review Sync Conflict…** below the map, then choose **Load
   Host Version**. RidgeCast shows the previous shared data, your draft,
   and the current host data together.
2. Under **Sites to review**, compare the values for each disputed field.
   Choose **Keep my value** or **Use host version** for each one. RidgeCast
   keeps latitude and longitude together, so two different moves cannot
   put a site at a third location. It also keeps antenna mode and aim
   together, and radio system assignments with their dependent settings.
   Decide every disputed field at a site, or leave all of them on
   **Decide later** to keep that site in your working file.
3. Check any whole-site or shared-settings choices. **Delete host site**
   removes the other editor's version for everyone. **Add as new site**
   gives your edited site a fresh ID after a host deletion or ID collision.
   **Use host version** accepts a host deletion or keeps the existing
   occupant of the ID, discarding your draft for that site.
   After a host restore, identical shared values can still leave a site's
   identity uncertain. Choose **Keep my site identity** if the host
   site is yours. This keeps your inventory key, local settings and
   references without sending the same values again. **Use host version**
   discards those private details. Choose **Decide later** if uncertain.
   If you created a site offline and another editor used the same ID,
   matching values alone cannot identify it. **Add as new site** keeps
   both sites with separate IDs. Check for duplicates before choosing it.
4. Under **Unrelated changes**, check **Send these unrelated changes**
   to include independent edits. For example, your rename can travel
   with another editor's height adjustment. Custom attributes merge by
   key. Identical changes need no second upload.
5. Choose **Preview Final Network** and expand **Preview final sites and
   settings** to inspect the result. Check any reassigned IDs and antenna
   targets. If a target, system or group would be missing, correct the
   draft or change the choices and preview again.
   If a host antenna would point to a different site in your working
   file, resolve the site ID collision before applying other changes.
6. Applying the review resets the current undo history. For a pre-merge
   copy, choose **Export My Draft…** and wait for **Local copy saved**.
   Then choose **Apply Reviewed Changes**. RidgeCast checks the host again.
   If the host changed, review the new preview. Choices that still match
   can carry over. Check the unrelated changes again before sending them.
   A later race can still cause another refusal. Wait for **Your edits
   uploaded** after resolving all conflicts.

**Cancel Review** stops a pending check without replacing your working
file. If you disconnect, reconnect and choose **Check Host Again**.
If your access ends, you can still export your draft. Contact the network
administrator for renewed access.

Choose **Export My Draft…** at any point to save a standalone project.
Wait for **Local copy saved** before using that export as a backup.
The [two-site conflict check](host-an-online-network.md#optional-conflict-check)
walks through sending one edit while leaving another for review.

If the host times out without a reply, RidgeCast keeps the pending changes
and retries the same upload before sending newer edits. This gives the host
a chance to return the result it already saved. If the host can no longer
confirm that result, RidgeCast stops and keeps the draft for review.

## Create an empty online network

You need a RidgeCast-compatible HTTPS host and its publisher token.
Follow [Host an online network on Cloudflare](host-an-online-network.md) to
set up or upgrade the host.

1. In Basic or Advanced, choose **File → New Online Network…**. Give the
   network a name and enter the HTTPS host and publisher token. Verify the
   host shown in the form. Leave the token field blank to use the saved
   publisher token for that host.
2. Choose **Save Admin File…** and select a private location for the
   `.ridgecast-online` file. **Anyone with this file can administer this
   network. Keep it private. Use view or edit links to share the network.**
   The file stores the admin key in plain text. Keep it and any backups
   in storage accessible only to the intended administrators.
3. Resolve any unsaved changes in the current document when prompted.
   RidgeCast saves the admin file before asking the host to create the
   network. When the status below the map reads **Your edits uploaded · Administrator**,
   add sites and wait for **Your edits uploaded** to confirm they reached the host.

To return as administrator, choose **File → Open Network…**, select the
working file, verify the displayed HTTPS host, and choose **Open Working
File**. A copy of the file grants the same access on another computer.
Use **File → Export Local Copy…** for a standalone project without
connection credentials. An older admin file first requires **Connect**
while online, which downloads the data and upgrades the file in place.

If the file is lost or someone else may have copied it, contact the host
operator. They can [disable access from that file](host-an-online-network.md#disable-access-from-a-lost-or-exposed-admin-file)
and help review the network's invitations and sites.

If creation is interrupted, reopen the saved admin file and choose
**Connect**. RidgeCast first checks whether the network already exists.
If prompted, enter the host publisher token and choose **Retry Creation**
to resume with the same admin file. If RidgeCast asks for a host upgrade,
have the host operator update the Worker before retrying.

## Create or revoke invitations

1. Open the network as an administrator or publisher. Choose
   **File → Manage This Network…**.
2. Choose **View** or **Edit**, set the lifetime, and optionally enter a
   name to identify the recipient or purpose. RidgeCast assigns a name
   that includes the role and an invitation ID if you leave the field blank.
3. Choose **Create Invitation**, then **Copy New Link**. RidgeCast asks
   before closing if you have yet to copy the link. If you choose
   **Close Without Copying**, the invitation stays active and is listed
   for revocation. Copying the full link is available only in the session
   where you create it. Share it only with the intended recipient. Anyone
   who gets the link can use or forward it.
   Tell the recipient the expected HTTPS address, including the port if
   present, through a channel they trust.

Choose **Refresh Invitations** to reload the list of active invitations,
their access, and when they expire. To end access for one link, select
**Revoke** on its row and choose **Confirm Revoke**. The link fails on its
next request. Other invitations and the admin file keep their access.
People can still use local copies they have already saved.

**Unpublish…** removes the online network and ends access for its working
files and invitations. Existing working files can still open offline.
RidgeCast offers to export a standalone copy during confirmation and
after unpublishing.

### Limits for shared networks

A shared network can contain up to 1,000 sites, 256 radio systems and 256
groups. Its frequency must be between 1 and 6,000 MHz. Each site can use
up to 32 KiB of stored data, and the network has 1 MiB total for sites,
radio systems and groups. Large measured antenna patterns and long custom
notes count toward those limits. If publishing fails for size, reduce the
data included with the sites or publish a smaller set of sites.

## When a shared network is unavailable

Enable **Settings → Work Offline** to prevent new requests. Reopen the
working file to view its last saved sites and use any terrain and coverage
already cached on this computer. When you have edit access, completed
shared edits remain in the file until RidgeCast can reconnect.

For a host outage or expired invitation, ask the person who supplied the
link. RidgeCast connects directly over HTTPS. If a workplace or school
requires a proxy, contact the network administrator about direct HTTPS
access to the host or try a network that allows it.

**Cancel Open** keeps your current network open and discards the requested
load. An HTTPS request already in progress may take up to 30 seconds to
finish. Wait for it to finish before starting another online operation.
