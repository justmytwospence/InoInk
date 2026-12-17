# Setup, update and removal

## What you need

- A Kobo, or a Tolino running Kobo firmware (the README lists which models are expected to work).
  InoInk replaces the normal Kobo interface while it runs and restores it when you quit. Firmware
  4.6 or newer; only the models and firmware README > Status lists as tested have been run on
  hardware, and compatibility is only established by the tests in `doc/INOINK-ACCEPTANCE.md`.
- [NickelMenu](https://pgaskin.net/NickelMenu/) (a launcher entry) is optional but recommended.
  Without it, start `.adds/inoink/current/inoink.sh` any way you launch scripts.
- An Inoreader account with API access. Inoreader's developer portal states that the API is for
  public apps on unsupported platforms and otherwise needs a Pro plan; confirm your plan allows
  it. Requests are limited per day in two zones (reads and writes); the limits depend on your
  plan. InoInk reads the real limits from the server's response headers and shows them in
  Settings > Inoreader API budget.
- A registered Inoreader application. In Inoreader, open Preferences > Developer API
  (https://www.inoreader.com/preferences/other), click **New application**, and set Name
  `InoInk`, Platform Other, Redirect URI `https://justmytwospence.github.io/InoInk/callback.html` and OAuth scope
  Read and write. Save; the App ID (client id) and App key (secret) it shows are yours: **no
  secret is shipped in InoInk**. If New application is greyed out, the account already has an
  application: use it (InoInk then shares its daily budget) and pass its redirect URI to
  `authorize`. When that URI is not a `localhost` address, paste the address the browser ends
  on after approving into the terminal.

## Build

```sh
scripts/fetch-inputs.sh                 # downloads and verifies the pinned toolchain and sources
scripts/build-inoink.sh --target kobo   # cross-build (Linaro GCC 4.9.4) in a container
scripts/package-inoink.sh               # dist/inoink-<version>-kobo.tar.gz + source archives
```

Requirements on the computer: Docker, `curl`, `jq`. `scripts/build-inoink.sh --target desktop`
builds the emulator; `scripts/build-inoink.sh --run-emulator --data target/inoink-fixtures`
replays a scripted tour and writes screenshots to `target/inoink-emulator-shots`.

## Persistent live development profile

`scripts/preview-macos.sh` defaults to a live profile that syncs reading, saves, subscriptions and
other changes to your real Inoreader account; `--live` is an alias. Sync consumes the application's
API allowance.

On first use, open **Settings > Accounts > Set up from a phone...** in the preview and open the
setup address in a browser on this Mac or another device. Use your Inoreader application's
read-and-write details and complete consent once. The separate read-only snapshot authorization
cannot be used for this. No completed sign-in is asserted here.

The default profile is `.dev/simulator` in this checkout, protected by `.gitignore`; an absolute
`INOINK_DEV_DIR` selects another private profile outside Git checkouts. Only this reserved local
profile is allowed inside the checkout, and `.dev` must not be a symlink. The launcher verifies
that `.gitignore` protects its credentials and resolves its
physical path so aliases share a lock, refuses `.run.lock` path components and symlinked profile
data, and prevents sample resets from deleting live profile data. It retains the database,
settings, screenshots and refreshed tokens across launches, rebuilds, branch changes and deletion of `target`. Credentials
are plaintext local files; protect your Mac account and backups. Sign out intentionally through
Settings > Accounts. The launcher does not automatically sign back in.

If no durable profile exists, the launcher copies an existing `target/macos-preview/live` profile
and retains the original as `target/macos-preview/live.migrated`. That backup may contain plaintext
credentials; protect it too. An existing durable profile is not overwritten or merged with the
legacy profile. The former external default is not automatically migrated; authorize the new local
profile separately. The read-only snapshot remains separate and is never promoted to live.

## Real-article desktop sandbox

On an Apple Silicon Mac, `scripts/preview-macos.sh --inoreader` opens a local, offline preview
of your real Inoreader articles. The first run asks for an application client ID, client secret
and its registered callback URI without echoing them, then opens the Inoreader consent page.
Use a dedicated application registered for read-only access when possible; this keeps the Kobo's
authorization separate. The preview requests only `read` scope and rejects write-capable tokens.
Never paste credentials or callback addresses into chat, a shell command, or an issue.

It downloads up to 100 recent unread and 100 saved articles, along with subscriptions, folders,
annotations and cached content. This is a sample, not an account export; folder counts can
represent your entire account while the snapshot contains only part of it. Refreshes consume
Inoreader API quota; article pages, discussions and images may also be fetched from publishers.
OAuth tokens may be refreshed when downloading.

The preview then runs offline. Read, save, Archive and Undo change only the local copy and persist
between launches. `scripts/preview-macos.sh --inoreader --refresh` replaces those experiments
with a fresh snapshot; it does not affect the separate synthetic preview. Do not provision the
sandbox data directory onto a Kobo or enable online access for it.

The read-only credentials are kept separately in
`target/macos-preview/inoreader/auth/credentials.json`, protected by directory mode 0700 and
file mode 0600; they are plaintext local credentials, so protect your Mac account and backups.
The sandbox database, cached articles, settings and screenshots live in
`target/macos-preview/inoreader/state`. After confirming no preview or download is running, you
can remove `target/macos-preview/inoreader` to discard both snapshot and preview authorization.

Do not delete the snapshot auth directory while a refresh is in progress.

## Development and releases

1. Work on a branch and open a pull request against `main`. Its title is the commit message
   (conventional commits: `feat:`, `fix:`, `perf:`, `docs:` ...) and decides the release below.
2. Try it on a Kobo: connect it by USB and run `scripts/kobo-dev.sh` (add `--menu` the first
   time). It builds the working tree, uncommitted changes included, as a dev version such as
   `0.2.3-dev.4.1a2b3c4.dirty` (Main menu > Status shows it), installs it and ejects the Kobo; your
   data is kept. Without Docker, or with `--ci`, it installs the package CI built for the pushed
   HEAD instead. To go back, install a release the same way, or write the previous release's name
   into `.adds/inoink/active-release`.
3. Note in the pull request what you checked, on which device and firmware, and with which build.
   Cases in `doc/INOINK-ACCEPTANCE.md` move from NOT RUN to PASS only with device evidence. For a
   change to the interface, a [screen review](INOINK-SCREEN-REVIEW.md) round shows every screen of
   the tour before and after; for one that may change speed or memory, the
   [device benchmark](INOINK-BENCHMARKS.md) times it on the Kobo.
4. CI must pass (`test`, `core`, `kobo`); the `kobo` job also uploads the package it built and the
   device benchmark (`kobo-bench`).
5. Squash-merge. Merging is releasing: once CI passes on `main`, the Release workflow tags and
   publishes the next version to everyone, with the Kobo package, the installer and `inoink-cli`.
   The version comes from the titles merged since the last release: `feat:` bumps the minor
   version, `type!:` or `BREAKING CHANGE:` the major, anything else the patch; changes that only
   touch docs, CI, tests or development tools (the desktop preview, screen review, the device
   benchmark) release nothing. `scripts/version.sh next` shows what merging now would
   publish. Versions are never bumped or tagged by hand.

## Install

1. Connect the Kobo by USB and tap **Connect** on it.
2. In a terminal on a Mac or Linux computer:

   ```sh
   curl -fsSL https://justmytwospence.github.io/InoInk/install.sh | sh
   ```

   The script finds the Kobo drive (or take `--device /path/to/KOBOeReader`), downloads the
   latest release's Kobo package, `install-inoink.sh` and `inoink-cli` (a binary fetched with
   `curl` carries no macOS quarantine flag), checks each against the release's `SHA256SUMS`, and
   refuses to go on when one differs. It installs the package like `install-inoink.sh ... --menu`
   (below), runs `inoink-cli setup`, ejects the Kobo and deletes what it downloaded. Options after
   `sh -s --`: `--device MOUNT`, `--version X.Y.Z`, `--accounts-only` (skip the install: sign in
   again or change accounts) and `--service inoreader|karakeep` (repeatable). To read it first,
   download `install.sh` from the project page and run `sh install.sh`.
3. `inoink-cli setup` asks for your Inoreader App ID, redirect URI (the project's redirect page
   unless you type another) and App key (hidden, or `INOINK_CLIENT_ID`, `INOINK_REDIRECT_URI` and
   `INOINK_CLIENT_SECRET`), opens Inoreader for you to approve and learns your account. It then
   offers [Karakeep](#karakeep) (address, then key at a hidden prompt or `INOINK_KARAKEEP_KEY`;
   Enter skips it). Secrets are never accepted on the command line. The result is written to
   `.adds/inoink/data/provision/accounts.json`.
4. Eject the Kobo, open the NickelMenu entry "InoInk". The computer only copies the package
   (`.adds/inoink/INSTALL.TGZ` and its checksum); InoInk unpacks and activates it when it starts,
   because folders and long file names created from macOS get renamed to `FSCK0000.000` by the
   Kobo's disk check. `data/inoink.log` says "installed release <version>". InoInk imports and
   deletes `accounts.json`, then syncs. Tokens refresh on the device; the Kobo's browser is never
   needed.

Doing it by hand: `scripts/install-inoink.sh dist/inoink-<version>-kobo.tar.gz /path/to/KOBOeReader --menu`
(`--menu` adds the NickelMenu entry when NickelMenu is installed), then
`inoink-cli setup --device /path/to/KOBOeReader`; or install with the
[browser installer](#browser-installer) and sign in on the Kobo ([Accounts](#accounts-on-the-kobo)).
`inoink-cli authorize --device` and `inoink-cli karakeep` still work and run the same setup for one
service.

**The redirect page.** Inoreader sends your browser to the registered redirect URI after you
approve. The project's `callback.html` page reads the sign-in's `state` (a random value plus the
address of the computer or Kobo that started it) and forwards the browser there, but only to a
loopback or private-network address; it stores and sends nothing. If the forward does not work
(some browsers restrict a public page opening a local address), copy the address the browser ends
on and paste it into the terminal (or into the Kobo's setup page): this works for any redirect URI.

**Why sign-in stays out of the browser installer.** The browser installer could only sign in if
Inoreader's token endpoint (`https://www.inoreader.com/oauth2/token`) answered web pages, and it
does not. It sends no `Access-Control-Allow-Origin` header, to preflight requests or to the token
request itself (checked in November 2026), so a page cannot read the tokens. The only way around
that is a proxy server, which would see the App key and tokens; InoInk has no server. If Inoreader
adds CORS headers, the page could write `provision/accounts.json` itself.

Security note: the client secret has to live on the Kobo because Inoreader's documented token
refresh needs it. The Kobo's storage is FAT with no file permissions, so anyone with the device
can read `credentials.json`, `share.json` and a waiting `accounts.json`. Earlier versions encrypted
the transfer to a key kept on the same drive, which protected nothing; that is gone, and files left
by an older `inoink-cli` (`*.age`) are deleted with a message. Use a dedicated application
registration and Karakeep key you can revoke.

## Linked pages and feeds

The linked-page reader is in development. Tap a link to open a single lightweight reader: a
loading screen offers Back to cancel, and Back returns to the previous reader at its position. If loading
fails, the error stays open with Retry and a QR code for opening the URL on another device. Reading
public pages requires network access but not an Inoreader login. Fetches allow only public HTTPS
addresses, including redirects; there is no JavaScript, cookie jar or website sign-in. A page that
cannot be extracted may need JavaScript or a sign-in, but the reader cannot diagnose the cause.
Offline sample and snapshot previews do not fetch links.

The reader preserves headings, lists, captions, simple tables and images where possible. Tables
with row or column spans are reduced to text rows, and missing, SVG or over-limit linked-page
images fall back to text. SVG images in downloaded articles remain supported. Page HTML and images are bounded and held in memory, not the article cache: Back history
retains at most four web pages and 32 MiB of source HTML and assets, dropping the oldest web pages
as needed while preserving the originating article or home. A linked page is temporary until
explicitly saved, and reading it does not change article progress or feed membership.

The URL-save implementation is in progress. Hold a link or use More on an opened page for
**Save page to Read later** or **Subscribe to feed**. The latter queues a feed subscription, not
a saved page. A save queues offline and sends when connected; a refusal is reported, and an
uncertain result asks you to check Read later before trying again. A server acknowledgement does
not mean that the page has already downloaded. Only the URL is sent, so
Inoreader may not be able to retrieve pages requiring sign-in. The save endpoint has not been
validated with the owner's account. See [API research](INOINK-API.md#research-saving-a-url-and-writing-progress).

## Accounts on the Kobo

Main menu > Settings > Accounts lists Inoreader and Karakeep with their state ("Signed in as
Ann", "Sends to keep.example.com"), and for each one that is set up:

- **Test** runs a sync (Inoreader) or asks Karakeep who the key belongs to.
- **Sign out** (Inoreader) or **Remove** (Karakeep) asks first. Signing out of Inoreader keeps the
  articles on the Kobo and stops syncing until you sign in again; links waiting for Karakeep stay
  queued. Signing in as a different Inoreader account opens that account's own database, as
  always.

**Set up from a phone** needs the Wi-Fi: it shows a QR code for an address such as
`http://192.168.1.20:41233/3f9c...` served by the Kobo itself, for 15 minutes. Open it on a phone or
computer on the same network to enter or change Karakeep, or to sign in to Inoreader (App ID, App
key and redirect URI; "Open Inoreader" takes you to approve, and the redirect page brings the
browser back to the Kobo, or you paste the address). The page is plain HTTP on your local network:
use it only on a network you trust. The random part of the address is the only password; it
changes every time the page is started.

## Browser installer

The project page (`site/`, published by the Pages workflow) installs, updates and removes InoInk
from Chrome or Edge, with the File System Access API: the user picks the KOBOeReader drive and the
page reads and writes it directly. Nothing is uploaded. `site/kobo.js` does the work and
`site/page.js` the page; there is no build step.

- **Device check:** `.kobo/version` gives the firmware (third field) and the hardware id (last
  field, whose last three digits name the model). The model's group (tested, expected,
  experimental) comes from the list in `site/kobo.js`, which must match the README's Status
  section (`tests/web-installer.test.mjs` checks it). Firmware older than 4.6 is refused; 5 and
  later is flagged experimental. Unknown models may install, with a warning.
- **Package:** on every Pages deploy `scripts/pages-site.sh` copies the latest release's Kobo
  package to `downloads/inoink-<version>-kobo-<sha256>.tar.gz` on the project site and writes
  `release.json` (version, size, SHA-256); the Release workflow starts that deploy after
  publishing. Served from the same site, the package downloads without CORS trouble. When
  `release.json` is missing the page falls back to the GitHub API, whose release files send no CORS
  headers, so it asks the user to download the package and choose it. Either way it compares the
  file's SHA-256 with the published value (`release.json`, or the asset digest GitHub publishes for
  the release named by the package's `VERSION`), then reads the archive like `install-inoink.sh`
  does: no absolute or `..` paths, a plain version name, the launcher files present.
- **Karakeep:** an optional form saves the address and key to
  `.adds/inoink/data/provision/accounts.json` (keeping any other waiting entry). The page does not
  check the key (Karakeep may not allow it from a web page); Accounts > Karakeep > Test does.
- **Install** writes exactly what `install-inoink.sh` writes, in its order: `INSTALL.SUM`
  removed, `INSTALL.TGZ` written and read back (its `cksum` must match), `current/inoink.sh`,
  then `INSTALL.SUM` last, and with NickelMenu present the entry `.adds/nm/inoink`. All names are
  8.3. The Kobo installs the package the next time InoInk starts.
- **Remove** has three levels, the same as `remove-inoink.sh`: keep data (default), reset
  settings (`--reset-settings`: also `data/Settings.toml` and `data/config.sh`) and delete
  everything (`--purge-data`).

Tests: `node --test tests/web-installer.test.mjs` runs the installer under Node against a real
directory and compares the result with the scripts, file for file, then runs the Kobo's launcher
in install-only mode on it. `node tests/web-installer-chrome.mjs <published package>` drives the
page in headless Chrome with a fake Kobo in the browser's private file system (it needs Chrome
and the network; not in CI).

## Quitting

Quit returns to the Kobo interface in a few seconds, on every model, with or without the Wi-Fi.

On MediaTek Kobos (Libra Colour, Clara Colour, Clara BW, Elipsa 2E), restarting the Kobo interface
while its Bluetooth service runs can crash the kernel as it reloads the Wi-Fi and Bluetooth drivers
(koreader/koreader#12739); the device then reboots uncleanly and may show its setup screens. So when
the Bluetooth service is running at quit (Bluetooth was on in the Kobo interface), InoInk reboots the
Kobo cleanly instead, which takes about half a minute. Without Bluetooth, restarting the Kobo
interface after InoInk used the Wi-Fi was clean on a Libra Colour (firmware 4.46.23852). If quitting
ever reboots your Kobo uncleanly, put `export INOINK_REBOOT_ON_QUIT=1` in
`.adds/inoink/data/config.sh` to always reboot on quit, and please open a Device report.

## Update

Run the install command again with the new package. Only `.adds/inoink/releases` and the small
`active-release` manifest change; `.adds/inoink/data` (database, cache, credentials, settings) is
never modified, and the database migrates itself on first start (after taking a backup next to
the database file). The previous release stays installed for rollback: write its name into
`.adds/inoink/active-release`.

The installer also replaces an existing NickelMenu entry (`.adds/nm/inoink`), so it always has the
current start-up check below; `--menu` adds the entry when there is none.

## Start-up check

When you open InoInk, it checks itself before the Kobo interface stops:

- **Damaged or incomplete install.** Each release carries a `MANIFEST` of its files with their
  checksums and sizes. The Kobo checks the checksums when it installs a release (an update whose
  unpacked files differ is not installed) and the sizes every time InoInk starts. If a file of
  the active release is missing or has the wrong size, or the release could not be loaded last
  time (`LOADFAIL` in its folder, written when the program fails to load), InoInk starts the
  previous release instead and says so. When no release can start, the Kobo interface keeps
  running and the NickelMenu entry shows a message "InoInk can't start" saying what is wrong
  and to reinstall. Reinstalling (the install command again) fixes it and keeps your data.
  `data/inoink.log` names the files.
- **Untested model or firmware.** On a model and firmware combination nobody has reported on
  (README > Status lists the tested ones), InoInk opens a page once that names the model and
  firmware and asks for a Device report. It shows again only after a firmware update. The
  `device check:` line in `data/inoink.log` gives the verdict each start. To see the page on a
  tested Kobo, put `export INOINK_CHECK_FIRMWARE=4.99.0` (any untested version) in
  `data/config.sh`, and delete `data/device-notice` to see it again.

The NickelMenu entry runs `inoink.sh --check` first and `inoink.sh --why` if the check fails.
Without NickelMenu (any other script launcher), `inoink.sh` still falls back to the previous
release and never stops the Kobo interface when nothing can start, but cannot show the message;
run `inoink.sh --why` to read it.

## After a Kobo firmware update

InoInk's own files (`.adds/inoink`) survive firmware updates, and so does the menu entry in
`.adds/nm`. NickelMenu itself may not: on firmware 5 and newer an update replaces the Kobo's
system, which removes NickelMenu and with it the InoInk entry (firmware 4 updates keep it).

- To have it come back on its own, install
  [NickelModManager](https://github.com/nicoverbruggen/NickelModManager): on firmware 5.18 and
  6.0 its **Restore after firmware updates** setting (on by default) reinstalls it and the enabled
  mods it manages, such as NickelMenu, after supported firmware updates. Check the setting on its
  About page.
- Otherwise, reinstall NickelMenu after the update (its `KoboRoot.tgz`, or the build for your
  firmware, into `.kobo` on the Kobo). The InoInk entry is back as soon as NickelMenu is; if
  `.adds/nm/inoink` is gone, run the InoInk installer with `--menu` again.
- Until then, start `.adds/inoink/current/inoink.sh` with any other script launcher.

On its first start on the new firmware InoInk shows the untested-firmware page once (unless that
firmware is already listed as tested). Please send the Device report it asks for.

## Remove

Use **Remove InoInk** in the [browser installer](#browser-installer), or:

```sh
scripts/remove-inoink.sh /path/to/KOBOeReader                   # keeps your data
scripts/remove-inoink.sh /path/to/KOBOeReader --reset-settings  # also deletes the settings
scripts/remove-inoink.sh /path/to/KOBOeReader --purge-data      # deletes .adds/inoink completely
```

Both remove the releases, the launcher, a package waiting to be installed and the NickelMenu
entry. Highlights and notes made on the Kobo live only in its database: export them with
`inoink-cli highlights` before deleting everything.

## Everyday use

- Three tabs sit under the top bar. **Newsfeed** shows unread articles from everything you
  follow. **Browse** lists where they come from: two chips at the bottom switch between your
  **Folders** (in Inoreader's order, then your monitoring feeds) and every one of your **Feeds**
  (A-Z, each listed once even when it is in several folders). The footer label sorts the list
  (folders: Inoreader's order, name or most unread; feeds: name or most unread) and remembers a
  choice for each; with Feeds showing, the search button narrows the list by name. Tap a folder
  or feed to read it: the tab then names it ("Finance (2) ▾"), and tapping it or Back returns to
  the same page of the directory. **Read later** is your saved articles; tap it again for Read
  later, the Archive (Inoreader's Archive, the saved articles you finished and kept), Web pages
  (pages saved from outside your feeds), Annotations and your tags. The numbers are unread counts
  on the device.
- **Tap a headline to read it.** Each headline has a bookmark ribbon at the right of its title
  (an outline, filled once saved): **tap it to save for later** or remove the save. **Hold a
  headline for its menu**: Save for later (Restore to Read later in the Archive), Mark read, Archive (Remove from Archive in the Archive; it asks first, because Inoreader then forgets the reading progress), Mark read up to here, Mark read from
  here down (both include that headline and follow the list's order; not shown in Read later),
  Go to feed (its feed's list in Browse), Details and Select. In Details, the source is a link to
  the same feed.
- A bar along the left edge marks an unread headline this Kobo has not shown you before. It stays
  while you are in the list and is gone the next time you come back (after an article, waking, or
  switching lists). Seen is kept on the Kobo only; Inoreader and your other devices do not know
  about it. The numbers in tabs and folders still count unread articles.
- **Selection mode** marks or saves many articles at once. Enter it from the check-box button in the
  top bar (press it again to leave) or a headline's menu (Select). Tap a headline to tick it, hold one to
  tick everything from the last ticked headline on this page, and page as usual. The footer offers
  Read, Unread, Save, Unsave and Select (add this page, whole list, seen not saved, none, cancel);
  the cross at the top left cancels. Selection keeps its own footer and page arrows rather than
  a bottom Back. A change applies to exactly the ticked articles, and the
  Undo reverts it.
- The top bar keeps what you only read (clock, battery) on the left and every button on the right:
  search, select articles (check box), mark this list read (circled check mark; asks first, saved
  articles stay unread), sync,
  Wi-Fi, light, menu.
  The sync icon shows a dot and turns while a sync runs; the main menu and Main menu > Status show when the last sync was (Synced just now, 5 min ago, 2 h ago, yesterday, then the date, such as Nov 14).
- InoInk syncs when it starts, wakes or gets a network connection (at most every 15 minutes), and
  sends your changes a few seconds after you make them; there is no timer keeping the Kobo awake.
  Tapping sync while the Wi-Fi is off turns it on for the sync and off again afterwards. A sync
  that comes due on its own waits for the Wi-Fi (Main menu > Settings > Automatic sync Wi-Fi >
  Wait for Wi-Fi, the default), or turns it on too (Turn on Wi-Fi to sync). InoInk only turns off
  Wi-Fi it turned on itself. After 3 failed syncs in a row InoInk stops
  syncing on its own until the Kobo wakes or you tap sync. Timers, Wi-Fi rules and storage
  writes: [INOINK-POWER.md](INOINK-POWER.md).
  A sync with nothing new costs one Inoreader request. Settings > Inoreader API budget shows
  today's reads and writes against the limits Inoreader reports, when they reset and how many
  requests the last sync used.
- Math and diagrams: formulas from KaTeX, MathJax, MathML and plain LaTeX are typeset on the Kobo (sized with the text, offline once downloaded), and SVG images are shown. A formula that cannot be typeset appears as its LaTeX source. Formulas appear in articles downloaded after updating; Load original page re-downloads one. Tapping a formula enlarges it.
- A thin bar along the bottom of an article shows where you are: one segment per page, dark up to the
  page shown, while each can be at least 6 mm wide (so landscape fits more than portrait, up to 20), otherwise a line.
- On the last page of an unread list a card says "Mark N read": one tap marks the articles of
  this list you were shown (in any visit) that are still unread and not saved, and Undo
  reverts it. Nothing is marked read by turning pages. After any bulk mark-read (this card, the
  top-bar button, up to / from here, or Read in selection mode) InoInk sends the change and
  fetches new articles at once instead of waiting for the usual 15 minutes.
- The footer has three labels, each opening its own menu: what is shown ("Unread ▾": unread only
  or all; in Read later and the Archive, by reading progress), the grouping ("No grouping ▾": none,
  new first, unread first, by source) and the sort ("Newest ▾": newest, oldest, shortest, longest,
  title, source; recently saved in Read later). Each view
  remembers its own choice; defaults are unread only for the Newsfeed, everything for Read
  later, and everything with unread first for folders and feeds. Loading older articles from
  Inoreader at the end of a list only works with all articles, no grouping and newest first.
  In Browse the footer label sorts the folders or feeds instead.
- The footer shows the page and how many there are ("2 / 7"; "+" when older articles can be
  loaded from Inoreader), and the page indicator sits just above it, under the headlines: one segment per page with the page shown
  dark (a short dark stretch on a line when there are too many pages for segments). Swipe or use the page
  paired arrows at the right of the footer to move between list pages. The bottom-left Back clears
  an active search first, then returns a folder or feed to Browse's directory and a saved list
  to Read later's list of views. At root
  and in the view pickers its slot is blank; show, grouping or sort preferences alone do not make
  a parent. Inside a folder, **Feeds ▾** in the top bar opens a menu to switch between the
  folder and its feeds; the arrow at the top left also goes back to the list of views. An open menu
  takes precedence: the first tap outside dismisses it, and a second tap can navigate.
- In an article, tap the left or right third of the reading area to turn pages and the middle to
  show or hide the top and bottom action bars together. The bars open hidden; the page-progress
  strip stays visible. When shown, the bars temporarily cover content without changing the page
  layout or pagination. This also applies to comments and loaded linked pages, not to Home,
  image, or loading/error screens. On loading/error screens, Back stays at the bottom left.
  The top bar shows the article title at the left, then Aa, Star, Archive and More (link posts
  also get a comments icon before Aa). Tapping the title does nothing. The bottom
  action row has Back at the left, time left and your place in the list in the middle, and paired
  arrows at the right for adjacent articles. A missing neighbor has a gray, inert arrow. Comments
  and linked pages have Back and status but no article arrows. Aa opens the text panel (text
  presets, font, size, line spacing, margins, alignment); its
  settings apply to every article. While you drag the size, line spacing or margin slider the page
  above the panel follows (a quick, rougher e-ink update), and letting go redraws the screen
  cleanly; the word that began the page stays on it. The font menu lists the bundled e-ink fonts
  Libron (the default for new settings; an existing setup keeps its font until you pick Libron in
  Aa), NV Bitter, NV Jost and NV Literata, Libertinus Serif, and the fonts in
  the Kobo's `fonts` folder (if one of those has the name of a bundled font, the bundled one is
  used), each in its own face.
- Text presets are the row of cards at the top of the Aa panel: each shows "Aa" in its font and
  its name, and tapping one applies its font, size, line spacing and alignment (margins stay as
  they are). InoInk comes with Default (the out-of-the-box text), Bookish (NV Literata,
  justified), Modern (NV Jost) and Sturdy (NV Bitter). Once you change the text, the card in force
  gets an asterisk (`Bookish*`): **Update** saves the change into it, **Save as new** asks for a
  name (it suggests one like "NV Jost 11") and puts the new preset first. Hold a card to delete
  it. With more than four presets the last cell shows the page (`1/2 ›`); tap it for the next
  cards. Presets live in `Settings.toml` (`[[reader.text-presets]]`).
- The bar's More holds Mark read/unread, Tags, Send to Karakeep, Show
  QR code, Export highlights, Contents (when the article has headings: tap one to go there), Details (including summaries, your highlights and annotations returned by Inoreader) and Load original
  page (the article switches to the full page in place, from the top, when it arrives).
- Return: after a jump (a footnote or a link to another part of the article, a heading chosen from
  Contents, or the Article | comments switch) a "Return to page 3" (or "Return to the article")
  button replaces the title in the top margin. Tap it to go back where you were; hold it to stay
  and dismiss it. It also goes away when you page back to that page yourself. This in-document
  Return is separate from the footer Back, which leaves the current screen.
- Swipe left or right to turn pages. Paging past the last page opens the end-of-article popup: choose what happens to the article (Mark read by default; Archive, which moves it to the Inoreader Archive and leaves its read state alone, when it is saved, with Undo in the main menu, and preselected on a saved article if you chose it last time; or Keep unread), see the next article of the list, and tap Next article (or swipe on, or press forward) to open it, or tap Back to list. Swiping back, the back button or a tap outside closes the popup. Swipe up or hold the forward button
  for the next article of the list without the popup; swipe down or hold the back button for the previous one (swipe directions follow Settings >
  Page-turn buttons: Inverted swaps them; it reopens where you left it; paging back from the first page opens its last page). Changing
  articles never marks one read: use Archive or Mark read. After the last article of the list you are
  back at the list. When the action bars are shown, the footer's paired ‹ and › at the right open the previous and next articles, not pages.
  The article's title stays in the top margin of every page after the first. Straight quotes,
  `--` and `...` in articles are set as curly quotes, dashes and ellipses, and lines are hyphenated
  in the article's language when InoInk can tell it (English otherwise). The previous and next articles download in
  the background while you read. Settings > Previous and next titles > Always also names them in
  a reserved band above the progress strip when neighbors are available, even when the action bars are hidden.
- Articles whose feed gives only a teaser (short text or a "Read more" link) are replaced by the full
  page when they are downloaded. InoInk learns which feeds do this; Manage > a feed > Full text sets
  Always or Never for one feed. Saving an article to Read later fetches its full page too, even from a
  feed InoInk has learned to leave alone (but not one set to Never), so its reading time and the
  Shortest first order are right.
- Highlights: hold a word in an article, drag to extend, then choose Highlight or Add Note. Hold
  a highlight to add, edit or remove its note, or to remove it, and to change its Style (shading,
  underline, dotted underline) or, on colour screens, its Colour (yellow, green, blue, pink, gray).
  The look you choose last is used for the next highlights; new highlights are shaded, yellow on
  colour screens and gray on others. Grayscale screens draw every colour as gray. They are saved
  on the Kobo and found again if the article text is later replaced (for example by Load original
  page). Styles and colours stay on the Kobo: Inoreader's annotations have neither. Inoreader's
  own annotations are underlined and read-only; hold one to see its note. Details lists both.
- Export highlights: More > Export highlights > Markdown or HTML writes every highlight made on
  the Kobo, grouped by article, to a new file in `.adds/inoink/exports`
  (`inoink-highlights-<date>-<time>.md` or `.html`; the HTML shows each in its style and colour).
  Connect the Kobo by USB to copy them. From a computer,
  `inoink-cli highlights --data /Volumes/KOBOeReader/.adds/inoink/data` prints them as Markdown
  (`--format html` as the same page; `--format json` gives Readwise's highlight fields; nothing is
  sent anywhere).
- Links in an article: tap one for the linked-page reader described above. Hold one for Open in
  reading view, Show QR code, Send to Karakeep, Save page to Read later or Subscribe to feed;
  the opened page's More menu has the same actions except Open.
- Items from Hacker News and Lobsters feeds are link posts: InoInk downloads the linked page and
  extracts its text itself (no credentials, not an Inoreader feature), and caches the thread from
  the site's public JSON. The bar shows a comments icon with the count (0 when there are none; just
  the icon before it is fetched). Tap it to read the comments; there it becomes an article icon that returns to the article.
  There is also a link at the end of the article; More has Refresh comments. Save, Archive and Read
  apply to the one item. On the comments page a thin line runs down the left of each reply branch,
  two levels deep (deeper replies say whom they answer: "↳ alice"). Each thread starts with ⁂; its
  first comment shows how many replies follow and Skip › jumps to the next thread. The top margin
  names the thread you are in (Thread 3 of 12). Ages are as of the last refresh (More > Refresh
  comments).
  Pages that cannot be extracted (paywalls, scripts, PDFs) fall back to the feed text with a note.
- Tap an image to enlarge it. The reserved bottom row has Back, −, Fit and +; the image fits in
  the area above it. Pinch or spread two fingers, or use − and + to zoom (up to 4x, less for very
  large images); drag to pan; double-tap to switch between fitting the image area and 2x around the
  tap. Fit restores the fitted view. The top Back remains available too. Each image keeps its zoom and position until InoInk
  quits. A grey "Image unavailable - retry" line is a retryable placeholder.
- Short messages appear one at a time, centred just below the top bar; a new one replaces the one showing. After **Archive** or a bulk change, the list updates without a message. **Main menu > Undo last change** restores the latest such change until it is replaced by another Archive or bulk change. There is no countdown; Undo is available for the current app session.
- Main menu: Follow a feed, Settings (where the previous and next titles show, the
  [sleep screen](#sleep-screen), automatic sync Wi-Fi, offline storage, how long to keep unread articles, page-turn buttons, rotation (also in an article's More menu; Portrait or Landscape stays
  until Auto), invert colors,
  Inoreader API budget), Manage (rename or move feeds between folders, unfollow, rename or delete folders, keep a
  folder offline, monitoring searches), Status (sync, changes waiting, Inoreader's daily limits,
  Karakeep) and About.
- The bulb icon opens the light panel: on or off, brightness and warmth. Sliding a finger up or
  down the left edge also changes brightness. InoInk starts with the light and the Wi-Fi state
  the Kobo had (the launcher writes what it found to `inoink.log`, on the line starting `launch:`).
- The Wi-Fi icon in the top bar is the only Wi-Fi control: tap it to switch Wi-Fi on or off (a
  dashed icon means switched on but not connected yet). InoInk uses the networks the Kobo
  already knows.
- Quit InoInk before connecting the Kobo to a computer. Suspend stops network work before the
  device sleeps.

## Sleep screen

Main menu > Settings > Sleep screen chooses what the Kobo shows while it sleeps:

- **Status card** (the default): "Sleeping" over a card with the number of unread articles in
  the Newsfeed and of articles in Read later (the counts in the tabs), when InoInk last synced
  ("Synced today at 9:41 PM"), changes still waiting to be sent, and the battery.
- **Current page**: the screen as you left it, an article or the list, with a small "Sleeping"
  label at the bottom.
- **Picture over the page**: the current page with one of your pictures over it. Copy PNG files
  into `.adds/inoink/screensaver` on the Kobo drive (create the folder; it sits next to
  `.adds/inoink/data`). Each time the Kobo sleeps one is picked at random and scaled to fit the
  screen without cropping. Transparent parts let the page show through, so a drawing with a
  transparent background sits on the page, while an opaque picture covers it. Colour pictures
  keep their colours on colour screens and turn to greys on black-and-white ones. Files over
  20 MB or wider or taller than 8192 pixels, and files that are not PNGs, are skipped; with none
  left the page shows on its own. Settings > Sleep screen reminds you of the folder while it is
  empty.
- **Logo**: Plato's screen, "Sleeping" with the logo, or the image named under
  `[intermissions]` in `.adds/inoink/data/Settings.toml`.

Main menu > Settings > Article sleep screen chooses what it shows instead when the Kobo sleeps
with an article open (not its comments, a linked page, Details or the list):

- **Same as general** (the default): whatever Sleep screen says.
- **Magazine cover**: the publication over a rule, the article's first downloaded photo, the
  headline in large type, and at the bottom "Sleeping" with how far you have read (as the
  article's footer says). The photo is the first picture of the article version you have open
  that is at least 320 pixels on its long side and not a thin strip; icons, formulas and
  pictures not downloaded are skipped. Without one the headline fills the cover. Anyone who
  sees the Kobo sees the headline, so this is off until you choose it.
- **Status card**, **Current page**, **Picture over the page** or **Logo**, as above, only for
  articles.

Choose Same as general to go back.

Powering off (holding the power button, a nearly empty battery, or the automatic power-off after
days asleep) shows the status card in white on black with "Powered off", whichever is chosen
above, except Logo, which keeps Plato's dark "Powered off" screen.

The screens are drawn from what is already on the Kobo: the counts and the time of the last sync
from its database and the battery level. Going to sleep never turns on the Wi-Fi, downloads or
writes anything for them. Each screen is shown with a full refresh, which also clears ghosting
from the page. The choice is saved in `Settings.toml` as
`sleep-screen` (`status-card`, `current-page`, `picture` or `plato`) under `[inoink]`, and the
article choice as `article-sleep-screen` (`magazine` or one of those; absent for Same as general).
The magazine cover reads at most four of the article's downloaded pictures (8 MB in all) from
the Kobo; it downloads and keeps nothing.

## Karakeep

Links and articles can be sent to [Karakeep](https://karakeep.app) (More menu, or by holding a
link). They wait in a local queue and are sent as soon as the network allows: "Sending to
Karakeep" turns into "Sent to Karakeep" (or the reason Karakeep refused) once it is. Set Karakeep up in
any of three ways: while installing (`install.sh` offers it), later from the computer,

```sh
curl -fsSL https://justmytwospence.github.io/InoInk/install.sh | sh -s -- --accounts-only --service karakeep
# or, with inoink-cli: inoink-cli setup --device /Volumes/KOBOeReader --service karakeep
```

in the [browser installer](#browser-installer), or on the Kobo with Settings > Accounts > Set up
from a phone. The API key (create one in Karakeep under Settings > API Keys) is read from the
`INOINK_KARAKEEP_KEY` environment variable or a hidden prompt, never from the command line; the
computer checks it against your Karakeep before saving. Like the Inoreader client secret, the key
lives on the Kobo's FAT storage, which has no file permissions: use a key you can revoke. Main
menu > Status shows how many links are waiting or failed.
