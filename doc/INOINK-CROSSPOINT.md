# InoInk for CrossPoint

This experimental SD-card plugin targets stock CrossPoint 2.0.0. It opens an Inoreader catalog on the reader and downloads individual articles as EPUBs. Once downloaded, they can be read offline in CrossPoint’s Library. This edition is read-only: opening or finishing an article does not change Inoreader. The standalone Kobo edition is unchanged and does not need this companion.

Hardware acceptance is tracked separately in [INOINK-ACCEPTANCE.md](INOINK-ACCEPTANCE.md). No CrossPoint device has been verified yet.

## Build and authorize the companion

Run the companion on a Linux or macOS computer your reader can reach. Use a separate private data directory and a separate OAuth authorization, not files copied from a Kobo or preview. From the source checkout:

```sh
cargo build --locked --release -p inoink-cli -p inoink-crosspoint
install -d -m 700 "$HOME/.local/share/inoink-crosspoint"
target/release/inoink-crosspoint setup --data "$HOME/.local/share/inoink-crosspoint"
```

In Inoreader's **Preferences → Developer API**, register the exact redirect URI `https://justmytwospence.github.io/InoInk/callback.html`. If the static InoInk plugin is already installed, open its settings card in CrossPoint's web UI and choose **Sign in with Inoreader**. Otherwise open `http://127.0.0.1:8788/setup` on the computer running setup. Enter `confirm CODE` with the displayed code in its terminal, then enter the App ID and App key on the temporary local setup page and approve read access in Inoreader. The setup page reports success or offers a callback-paste fallback. You can close the browser afterwards.

The setup page is loopback-only: `127.0.0.1` means the computer running the browser. For a remote host, use an operator-controlled SSH loopback forward; do not expose setup to the LAN. Keep `credentials.json` private (mode `0600`). To renew authorization, stop the companion, run setup again, enter `reauthorize CODE` with the displayed code and authorize the **same** account; use a new data directory for a different account. As a terminal fallback for a **new, empty** dedicated data directory, `inoink-cli authorize --scope read` can create its initial credentials file before the companion starts. Do not use it to replace credentials in an existing companion directory: it does not enforce the companion lock or account binding. For reauthorization use `inoink-crosspoint setup`. Never put secrets on the command line.

## Pair and install

Use a trusted private network. **CrossPoint 2.0 does not verify certificates for its plugin HTTP client**, and the reader’s pairing token is stored in plaintext on the SD card. Do not forward the port, expose it to the public internet, or use the plugin on a shared or untrusted network. Each reader gets a revocable token for the companion, never an Inoreader credential.

Use the companion’s real private IPv4 address in both commands below; `192.168.1.20` is an example. Allow the port through the host firewall only on the trusted network. `serve` defaults to loopback when no listen address is given.

```sh
stage=$(mktemp -d)
target/release/inoink-crosspoint pair \
  --data "$HOME/.local/share/inoink-crosspoint" \
  --origin http://192.168.1.20:8787 --out "$stage"
target/release/inoink-crosspoint serve \
  --data "$HOME/.local/share/inoink-crosspoint" --listen 192.168.1.20:8787
```

Record the printed pairing ID. For a source-first install, copy the generated `inoink` folder from the staging directory into `/plugins/` on the SD card. If the static InoInk plugin is already installed, copy only the generated `config.json` into its existing folder instead. Delete the staged copy after transfer. Enable **Settings → Connectivity → Plugins**, then reboot after installation. Leave the companion running when you want to browse or download; no browser needs to stay open.

## Browse, download and read

Open **Home → Plugins → InoInk**. Browse Unread, Read later, Archive, or a folder or feed, or search the companion’s indexed articles. Select an article and download; open the downloaded EPUB from **Library**. Files normally live under `/InoInk/`. Use CrossPoint’s file management to remove books; ending a pairing or changing Inoreader lists does not delete offline copies.

The first sync may take time. A catalog that reports it is unavailable can be retried after sync. The companion refreshes roughly every 15 minutes; it serves local results when Inoreader is unreachable. Catalogs are bounded by the shared sync engine and aren’t a complete Inoreader history. Search covers cached text, the folder/feed picker has at most 64 entries, and newly synced rows can shift pagination. When no cached article is ready, the export may use the sanitized feed version. Missing images stay missing; EPUB export does not fetch new content.

## Revoke a reader

```sh
target/release/inoink-crosspoint revoke \
  --data "$HOME/.local/share/inoink-crosspoint" --device PAIRING_ID
```

This stops future catalog and download requests. You can also delete `/plugins/inoink/` and any private downloads from the SD card. Pairing again generates new credentials and file identities; older EPUBs are not automatically removed.

Automatic mark-read on completion is deferred until stock-device behavior is verified. The current plugin does not subscribe to or send reading events, and does not send reading positions, star or archive changes, or highlights.
