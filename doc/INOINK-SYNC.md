# How synchronization works

## Principles

- **Inoreader is the source of truth.** The local database holds a copy and your pending intent.
- **Save first.** Every change (star, read, tag, folder, subscription) is committed to SQLite
  in one transaction before the interface reports it; the screen updates from that commit.
- **Server state and pending intent are separate.** Each article has a last-known server value per
  membership (read, starred, archived, each tag) and, if you changed it, a pending intent.
  The interface shows the intent when there is one, else the server value.
- **Acknowledged means the server said OK.** An intent is cleared only by a successful response,
  and only the generation that was sent: a newer value you set while the request was in flight
  stays pending.
- **Redundant changes collapse.** Starring and unstarring while offline sends nothing if the final
  value equals the server's. Archive is one request (add archived, remove star), and so is saving an archived article again.
- **Tags are independent.** Each tag is its own membership; adding one never rewrites the others.

## Reconciliation

Starred and unread are reconciled with Inoreader's lightweight ID listings (`stream/items/ids`,
1000 per page), then missing articles are fetched with `stream/contents`. Old articles starred
elsewhere are found because the listing does not depend on publication time; they are downloaded
for offline reading regardless of age.

An article is only marked as having *left* a collection if a **complete** listing omits it **and a
second complete listing agrees**. A failed, partial, looping or page-capped listing never removes
anything. Leaving Starred does not delete the article or remove it from All articles or a folder.
A snapshot that began before one of your acknowledged writes cannot overwrite it.

Each sync starts with one `unread-count` request, which lists every feed and folder with the
reading list's unread count and newest article and the starred total. A listing is skipped when
the server's count equals the articles stored with that state, the newest unread article is the
one seen at the last complete listing, and that listing is less than 6 hours old; so a sync with
nothing new costs one request. A change made elsewhere that keeps both the same (reading one
article and marking another unread, or starring one and unstarring another) arrives within 6
hours. Subscriptions, folders and their order are read again when the counts list a different set
of feeds and folders, after an organization change was sent or refused, and otherwise at most
every 6 hours (every hour for a sync you start).

## Archive

Inoreader's Archive (`user/-/state/com.google/archived`, undocumented) holds saved articles you
finished and kept. An article is in Read later or in the Archive, never both, and InoInk keeps
the two exclusive locally as the server does. Archiving sends one request (add archived, remove
the save) that keeps the reading progress; saving an archived article again sends the reverse.
An article's own data never says it is archived and `unread-count` does not report the stream,
so the Archive is listed (with the same two-pass absence rule as the other listings) on a sync
you start, in every cycle where Read later was listed (archiving elsewhere changes it), and
otherwise at most every 6 hours. Archived articles are not downloaded ahead of time; they
download when opened. Read state is never changed by archiving.

## Annotations

The Annotated stream (up to 200 articles) is read on every sync you start, and at most every 6
hours otherwise. An article's annotations are replaced whenever Inoreader returns them, so edits
made elsewhere arrive. Annotations removed elsewhere disappear only after a complete listing; if
the listing was cut short they stay until a later complete one. They are read-only here.

## Reading progress

For saved (starred) articles Inoreader keeps how far you read, shown on the website as In progress
and Finished. Its API does not document this; InoInk reads it from the starred stream with
`progress=1` (the 200 newest saved articles) on every sync you start and at most hourly otherwise,
and never writes it. Reading on the Kobo is recorded on the Kobo only, as the furthest point
reached. A row shows the further of the two, and Finished when either says so (Inoreader's own
threshold is 95%), so a "Start over" on the website does not undo progress made on the Kobo.
Progress Inoreader no longer reports (the article was unsaved elsewhere, where Inoreader drops it)
is forgotten after a complete listing. An article started on the website and not yet opened here
opens at about the same percentage of its text. Having been started counts as seen, never as read.
Archived articles keep their progress: Inoreader keeps it in the Archive, and it is read from the Archive stream the same way.

The website has a private Xajax progress writer, but no OAuth write contract has been verified;
InoInk does not call it. See [API research](INOINK-API.md#research-saving-a-url-and-writing-progress).
This does not provide Kobo-to-web progress sync.

## Conflicts

Pending local intent wins until acknowledged; after that, anything the server later reports wins.
Inoreader offers no revision history or conditional writes, so two devices changing the same item
while one is offline cannot be ordered: the last write to reach the server wins and the other
device observes it at its next sync. This ambiguity is inherent to the API.

Writes that set a state (read, star, archive, tags, folder membership, ordering) are safe
to send again, so a request that succeeded but lost its response is simply sent again. Writes
that are not safe to repeat (follow a feed, rename or delete a folder, create a monitoring
search) become "outcome unknown" and are resolved by reading the subscription and tag lists
before anything is sent again; a monitoring search whose outcome cannot be established is not
retried and is reported.

Inoreader silently ignores marking an article unread when it is older than its feed's first stored
item. InoInk checks the boundary, drops that change, says so, and shows the server's state.

## Quota and scheduling

The server's `X-Reader-Zone{1,2}-{Limit,Usage}` and reset headers are tracked per zone and persist
across restarts; until a header is seen a conservative estimate of 100 per zone is used and
labelled as an estimate. Automatic syncs leave a reserve (at least 5, or 10%) for requests you
make. On HTTP 429, all requests pause until the reset and the status line says so; pending work is
kept. Main menu > Settings > Inoreader API budget shows the server-reported usage and limit of
each zone, when they reset and how many requests the last sync used. Automatic metadata refresh
and reconciliation run at most every 15 minutes; writes are
debounced two seconds (ten at most). There is no timer: sync starts on launch, a wake or network
event, a committed change, or when you ask, so the device is never kept awake. Tapping sync
turns the Wi-Fi on for the sync when it is off; a sync that comes due on its own while the Wi-Fi
is off waits for it, or turns it on too (Settings > Automatic sync Wi-Fi). After 3 failed syncs in a row, syncs no longer start on their own until the device wakes
or you tap sync; pending changes are kept. Details, with every timer and the Wi-Fi rules:
[INOINK-POWER.md](INOINK-POWER.md).

## Offline content

Original API HTML is kept; a sanitized XHTML version and its images are derived from it.
Images download two at a time (16 MiB and 32 megapixel limits, redirects and private addresses
refused, GIF/WebP converted to PNG, large images scaled). Files are written atomically and
recovered after interruption. Starred articles and pinned folders are always kept; recent unread
(30 days) fill a 512 MB budget, oldest first; evicted articles are shown as not downloaded.
The content is what the feed provides: Inoreader's API exposes no flag saying whether it is an
excerpt, so InoInk says "Feed content" and offers **Load original page**, a best-effort extraction
from the public page that cannot recover paywalled or login-only text.

## URL saves

Saving a web page queues an arbitrary linked URL offline for Read
later, without inventing an article locally. An acknowledged
save and the subsequent content download are separate: the returned article ID remains pending
while bounded starred-stream refreshes fetch it, and a failed content GET must not replay the save
POST. Pending IDs and continuation survive restart. A lost or unexpected save response has an
unknown outcome: do not blindly retry; check Read later before trying again. The undocumented
endpoint and its OAuth use have not been tested against the owner's account; see
[API research](INOINK-API.md#research-saving-a-url-and-writing-progress).

## Shares

Links sent to other services (Karakeep) wait in a local outbox, separate from Inoreader state.
Queuing one is saved before the interface says "Sending"; the same link queued twice while it still
waits is kept once. Each sync pass sends the outbox first, up to 20 links, using the other
service's own credentials, so Inoreader's quota or sign-in problems never hold shares back and
shares never use Inoreader's quota. A transient failure (offline, server error) stops the pass and
keeps everything for the next one; a refusal (a bad key, a rejected link) marks that link failed and
is shown once. Sent links are deleted from the outbox. Main menu > Status shows how many are
waiting or failed.
