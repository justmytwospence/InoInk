# InoInk

Unofficial standalone Inoreader client for Kobo e-readers and Tolinos on Kobo firmware
(developed and tested on a Kobo Libra Colour, firmware 4.46.23852),
derived from [Plato](https://github.com/baskerville/plato) (AGPL-3.0-or-later).

## Policy

- InoInk is a history-preserving derivative of Plato, not a patch stack. The owner explicitly
  chose this over the strict fork-patch-stack convention: ordinary conventional commits on
  `main`, remote `upstream` = Plato, remote `origin` reserved for the owner's InoInk repository.
  There is no legacy Plato library mode. See `doc/UPSTREAM.md`.
- Never force-push `main`. Do not publish or open upstream PRs without asking.
- Never log or commit credentials (tokens, client secret, callback URLs). Secrets are never
  accepted on a command line.
- Other models are supported on a best-effort basis: never claim a model works without a device
  report; keep the compatibility list in README.md current. Tested model and firmware pairs live
  in `TESTED` (`crates/inoink/src/device_check.rs`), which drives the app's untested-device
  notice; a test fails unless README > Status names exactly those.
- Hardware claims need hardware evidence. Emulator and automated results are reported separately
  (`doc/INOINK-ACCEPTANCE.md`); unperformed cases stay NOT RUN.

## Workflow

- Every change goes through a pull request from a short bare-slug branch. `main` is protected: the CI
  checks `test`, `core` and `kobo` must pass, history is linear, merging is squash only and the PR
  title is the conventional-commit message. Never push to `main` directly.
- `gh` targets `justmytwospence/InoInk` (`gh repo set-default`). Never open a PR against
  `baskerville/plato`.
- Dev loop: test a branch on the owner's Kobo before merging. For a clean pushed HEAD with a green
  `kobo` job, prefer `scripts/kobo-dev.sh --ci` to install CI's package on the mounted Kobo.
  `--ci` cannot include untracked inputs. Use a direct `scripts/kobo-dev.sh` build when deliberately
  testing unpushed or dirty source; it builds a dev version (`<last release>-dev.N.<sha>[.dirty]`).
  A CI package build is not physical device acceptance: record device evidence in the PR (template)
  and, for acceptance cases, in `doc/INOINK-ACCEPTANCE.md`.
- Releases are automatic: merging to `main` is deploying to everyone. After CI passes on `main`, the
  Release workflow computes the version from the conventional-commit titles since the last `v*` tag
  (`scripts/version.sh next`: `feat` minor, `type!`/`BREAKING CHANGE` major, else patch; doc, CI and
  test-only commits release nothing), tags it and publishes the release. Never tag or bump versions
  by hand; the Cargo.toml versions are a `0.0.0` placeholder. So a PR title is a release decision.

## Layout

- `crates/inoink`: renderer-independent library (model, SQLite store, Inoreader API client,
  content pipeline, cache, sync worker). No UI dependency; testable without hardware.
- `crates/inoink-cli`: computer-side helper (`authorize`, `karakeep`, `highlights`, `provision`, `fixtures`, `verify-cache`, `acceptance`, and `snapshot-login` / `snapshot` for the desktop preview).
- `crates/inoink-crosspoint`: experimental host companion for the CrossPoint SD plugin
  in `contrib/crosspoint/inoink`; not part of the Kobo package (`doc/INOINK-CROSSPOINT.md`).
- `crates/core`, `crates/plato`, `crates/emulator`: inherited renderer, device and app code.
- `crates/inoink-bench`: on-device benchmark (own Cargo workspace, std only; `doc/INOINK-BENCHMARKS.md`).
  `scripts/review`: screen review page (Node, no packages; `doc/INOINK-SCREEN-REVIEW.md`). Neither ships.

## Commands

- `cargo test --locked -p inoink -p inoink-cli -p inoink-crosspoint`
- `cargo clippy --locked -p inoink -p inoink-cli -p inoink-crosspoint --all-targets -- -D warnings`
- `cargo fmt --all -- --check`
- `scripts/test-inoink.sh` runs the three above, the dev tools' checks (`crates/inoink-bench` with
  `--manifest-path`, `node --test scripts/review/review.test.mjs`) and the container and package tests.
- UI changes: `scripts/preview-macos.sh --capture`, then `node scripts/review/review.mjs round` / `serve`
  / `notes` for a screen review round.
