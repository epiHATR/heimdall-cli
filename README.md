# heimdall-cli

Command-line tools for Heimdall contributors. Upload the geostationary images your ground station receives (GOES, Himawari, GEO-KOMPSAT-2A, Meteosat…) to [geostationary.dev](https://geostationary.dev) and follow how they're processed.

## Quick start with SatDump

The easiest way to contribute: upload what [SatDump](https://www.satdump.org) has already decoded. Three steps, on the computer that runs SatDump.

**1. Install** (Linux, here a Raspberry Pi with a 64-bit OS; for other machines see [Install](#install)):

```sh
V=0.3.10; T=aarch64-unknown-linux-musl
curl -LO https://github.com/epiHATR/heimdall-cli/releases/download/v$V/heimdall-$V-$T.tar.gz
tar -xzf heimdall-$V-$T.tar.gz && sudo install heimdall-$V-$T/heimdall /usr/local/bin/
```

**2. Save your API key.** Register at [geostationary.dev/account.html](https://geostationary.dev/account.html), confirm your email, then create a key on the **Contribute** tab:

```sh
heimdall configure --api-key hmd_xxxxxxxx_xxxxxxxxxxxx
heimdall whoami                              # checks the key works
```

**3. Upload**, in the folder where SatDump writes `live_output`:

```sh
heimdall upload --satdump ./live_output --dry-run   # optional: what would be sent
heimdall upload --satdump ./live_output
```

That's all. Every scan in `live_output` becomes its own capture, newest first, and shows on the globe within a minute. The satellite, scan time, channels, their calibration and the projection all come from SatDump's `product.cbor`, so no other options are needed.

Each scan should go once: running the command again sends the old scans again, which the server rejects and still counts toward your hourly limit. To upload new scans automatically after every pass, use the script in the [documentation](https://geostationary.dev/docs#satdump-auto). Single passes, single scans and everything else are under [Upload](#upload).

## Install

`heimdall` is a single program with nothing else to install: no Python or other runtime.

### From a release (no Rust needed)

Each [release](../../releases) has a ready-made program for Linux (x86-64, and ARM for Raspberry Pi: `aarch64` for a 64-bit OS, `armv7` for 32-bit), macOS (Apple silicon and Intel) and Windows, with a `SHA256SUMS` file. The release notes list which file is for which machine. For example, on a Raspberry Pi with a 64-bit OS:

```sh
V=0.3.10
curl -LO https://github.com/epiHATR/heimdall-cli/releases/download/v$V/heimdall-$V-aarch64-unknown-linux-musl.tar.gz
curl -LO https://github.com/epiHATR/heimdall-cli/releases/download/v$V/SHA256SUMS
shasum -a 256 -c SHA256SUMS --ignore-missing
tar -xzf heimdall-$V-aarch64-unknown-linux-musl.tar.gz
sudo install heimdall-$V-aarch64-unknown-linux-musl/heimdall /usr/local/bin/
```

The Linux programs are static, so they run on any distribution. On macOS, allow the downloaded program to open with `xattr -d com.apple.quarantine heimdall`. On Windows, unpack the `.zip` and put `heimdall.exe` in a folder on your PATH.

### From source

With Rust 1.85 or newer ([rustup.rs](https://rustup.rs)):

```sh
cargo install --git https://github.com/epiHATR/heimdall-cli   # puts `heimdall` in ~/.cargo/bin
cargo install --path .                                         # or from a checkout of this repository
```

Or build it once and copy the program wherever you like, for example to a station without Rust:

```sh
cargo build --release               # → target/release/heimdall (heimdall.exe on Windows)
```

For a Raspberry Pi or another machine, build on that machine, or cross-compile with `cargo build --release --target aarch64-unknown-linux-gnu`.

## Set up once

1. On the Heimdall website, register, confirm your email, and create an API key on your account page.
2. Save the key:

   ```sh
   heimdall configure --api-key hmd_xxxxxxxx_xxxxxxxxxxxx
   heimdall whoami      # checks the key works
   ```

   The public server, `https://api.geostationary.dev`, is the default. For another Heimdall server (your own, or one on your network), save its address too: `heimdall configure --api-url http://192.168.1.10`.

   The key is stored in `~/.heimdall/config.json`, readable only by you. You can also pass `--api-key` on each command, or set `HEIMDALL_API_KEY` (and `HEIMDALL_API_URL`).

3. Optionally, preset details that are the same for every upload from your station:

   ```sh
   heimdall configure --default station_lat=21.0 --default station_lon=105.8 \
                      --default sdr="RTL-SDR v4" --default antenna="1.2 m dish" --default decoder="SatDump 1.2.2"
   ```

   Your station's location is stored rounded to 0.1°.

### Where settings are read from

A flag wins over an environment variable, which wins over the config file. The config file is the first of these that exists; it's used as a whole, not merged with the others:

1. the file named by `$HEIMDALL_CONFIG`;
2. `.heimdall/config.json` in the folder you run `heimdall` from;
3. `~/.heimdall/config.json`.

So a folder can have its own settings, for example a second station or another server. `heimdall configure --local …` creates the folder's file, starting from the settings in use, so it has your key too. After that, `heimdall configure` in that folder changes the folder's file.

### Log out

```sh
heimdall logout          # removes the config file in use: your key, server and upload defaults
heimdall logout --all    # removes every config file heimdall reads (this folder's, home, old location, $HEIMDALL_CONFIG)
```

This only forgets the settings on this computer. Your API key stays valid, so `heimdall configure --api-key …` logs you in again. To stop a key working anywhere, revoke it on your account page. A key set in `HEIMDALL_API_KEY` is still used until you unset it.

Version 0.1 kept its settings in `~/.config/heimdall/config.json`. That file is still read until `~/.heimdall/config.json` exists, and the next `heimdall configure` saves to the new place.

## Upload

See which satellites accept uploads:

```sh
heimdall satellites
```

### From SatDump's live_output (easiest)

SatDump writes one folder per scan inside `live_output`, for example `live_output/2026-12-06_14-33_gk2a_lrit_1.69214 GHz/IMAGES/GK-2A/2026-12-06_14-40-06/`. It holds `product.cbor` (the scan's description), the raw channel PNGs and its renderings.

Give `--satdump` the whole `live_output`, one pass, or one scan. When the folder has no `product.cbor`, its subfolders are searched, up to 5 levels down (hidden folders and links are skipped):

```sh
heimdall upload --satdump ./live_output                                                     # every scan of every pass
heimdall upload --satdump "./live_output/2026-12-06_14-33_gk2a_lrit_1.69214 GHz" --dry-run   # every scan of one pass
```

Inside a scan's own folder, `heimdall upload` with nothing else uploads that scan: without image files, `--composite` or `--metadata`, it uses the SatDump scan in the current folder.

```sh
cd "live_output/2026-12-06_14-33_gk2a_lrit_1.69214 GHz/IMAGES/GK-2A/2026-12-06_14-40-06"
heimdall upload --wait
```

When it finds several scans, each one becomes its own capture, newest first, and a summary follows. When overlapping passes recorded the same scan, only the fullest copy goes. A scan that fails doesn't stop the others, but a refused key, the upload limit or a lost connection does. With `--json` it prints a list with one entry per scan: `{"folder", "exit_code", "result"}`, or `"error"` in place of `"result"`. The exit status is 1 if any scan failed, else 3 if any was held for review. Flags that describe one capture (`--captured-at`, `--scan-end`, extra channel files, `--composite`) need one scan's folder. The server rejects a scan you've already uploaded (and it still counts toward the upload limit), so for ongoing uploads after each pass, use the script in the [documentation](https://geostationary.dev/docs#satdump-auto): it remembers what it sent.

From `product.cbor` it takes:

- the satellite and the scan time;
- each channel's table from pixel value to brightness temperature (or reflectance), so the server works in kelvin instead of guessing from the image's contrast;
- the exact projection, so the disk is placed without fitting it.

It sends the raw channels and the `*_map.png` rendering as the `overlay` mode. The downlink and frequency come from the live-output folder name. The other renderings stay at home, because the server makes those modes itself from the channels. Any flag still overrides what the folder says, for example `--sat-norad` for a satellite the CLI doesn't recognise. Check with `--dry-run` first.

### Channel images from another decoder

Upload one capture: its channel images, the satellite's NORAD number, and when the scan started (UTC):

```sh
heimdall upload --sat-norad 43823 --captured-at 2026-12-05T03:00Z IR105.png VI006.png --wait
```

Send **raw channels** when you can, because the server then renders the display modes itself (`color`, and `lrit-fd` from the IR band). The band is read from the file name: `IR105`, `VI006`, `WV063` (GK-2A), `C13` (GOES), `B13` (Himawari), `IR108`, `VIS006` (Meteosat), and so on. If the name doesn't say, write it after a colon:

```sh
heimdall upload --sat 43823 --captured-at 2026-12-05T03:00Z ch4.png:IR105 ch1.png:VI006
heimdall upload --sat 43823 --captured-at 2026-12-05T03:00Z ch4.png:10.5      # central wavelength in µm
```

### Finished images

Only have finished images? Send them as composites, one per mode, each as `FILE:MODE`. The modes are the products stations publish: `color` (true colour), `overlay` (IR with coastlines drawn in) and `lrit-fd` (the plain IR full disk). Images of one scan may differ in size; each is fitted on its own:

```sh
heimdall upload --sat 43823 --captured-at 2026-12-05T03:00Z \
  --composite color.webp:color --composite overlay.webp:overlay --composite lrit-fd.webp:lrit-fd
heimdall upload --sat 43823 --captured-at 2026-12-05T03:00Z --composite fc.png --mode color   # just one
```

Add reception details if you like; they're shown with your image:

```sh
heimdall upload --sat 43823 --captured-at 2026-12-05T03:00Z IR105.png \
  --downlink LRIT --frequency 1692.14M --symbol-rate 293883 --modulation BPSK --snr-db 7.4
```

`heimdall upload --help` lists every option. Useful ones:

| Option | What it does |
|---|---|
| `--wait` | Wait until processing finishes and print the outcome |
| `--dry-run` | Show the metadata and files that would be sent, without sending |
| `--scan-end TIME` | When the scan ended |
| `--image-type regional` | For a partial disk (also give `--sub-lon`, `--disk-center` and `--disk-radius`) |
| `--license` | `CC-BY-4.0` (default), `CC-BY-SA-4.0` or `CC0-1.0` |
| `--satdump DIR` | A SatDump scan folder (with `product.cbor`), or a folder above scans (searched 5 levels down; each scan is uploaded). Default: the current folder, when no image files, `--composite` or `--metadata` are given |
| `--metadata FILE.json` | Start from a full metadata document, for fields without a flag (such as calibration). Its files are read from the same folder |

Times can be written `2026-12-05T03:00:00Z`, `2026-12-05 03:00` (taken as UTC), `20261205T0300` or `2026-12-05_03-00-00`.

## Follow your uploads

```sh
heimdall status <id> --wait     # one upload
heimdall list                   # your recent uploads
heimdall list --status rejected
```

An upload is **queued**, then **processing**, then:

- **published**: it's on the globe;
- **held for review**: it looked unusual, so an admin will check it;
- **rejected** or **failed**: the note says why.

## Scripting

Add `--json` to any command for machine-readable output. `heimdall upload` exits with:

| Code | Meaning |
|---|---|
| 0 | Accepted (with `--wait`: published) |
| 1 | Error, rejected or failed |
| 2 | Bad options |
| 3 | Held for review |

With `--json`, a failure is also printed on stdout as JSON, so a script can tell a bad key or the upload limit
(stop) from a server hiccup (retry) or a capture the server refused (fix it):

```json
{"error": "upload limit of 60 files/hour reached", "kind": "http", "http_status": 429, "retry_after": 1200}
```

`kind` is `http` (the server answered `http_status`), `network` (couldn't reach it) or `usage` (bad options or files).

For example, after each SatDump scan:

```sh
heimdall upload --satdump "$SCAN_DIR" --wait --json
```

## Limits

Each server sets its own limits. The public server's defaults:

| | Files per hour | Volume per day (UTC) |
|---|---|---|
| Free | 60 | 10 GB |
| Station | 300 | 40 GB |

Every upload, on any tier, can hold at most 24 files, 16 MB per file and 100 MB in all. Accepted files are PNG, JPEG, WebP, TIFF, JPEG 2000 and BMP. With `--satdump`, the scan's `product.cbor` goes too when the server takes it (`product_file` in its `/v1/limits`), so the server can check the images against it; it stays home when you override the satellite or time, or add channels. Every image is checked for hidden content (data after the image, a program or script in its metadata) and refused if it has any. While processing, the server also rejects an image over 12,000 px on a side and files it already has; it refuses a capture time more than 5 minutes in the future, and a satellite that isn't open (`heimdall satellites`).

- Files count toward the hourly limit, not uploads: a 15-band Himawari or FY-4A scan uses 15 of them. One station sending 5 images every 10 minutes uses 30 an hour and about 7 GB a day at 10 MB per image, which fits the free tier. Satellites with many bands need the Station tier (ask the server's admin).
- Before sending, the CLI checks the capture against the server's limits (`GET /v1/limits`). A capture that's too large is refused with exit code 2: nothing is uploaded and nothing counts toward your limits.
- `heimdall whoami` shows how much of this hour's and today's quota you've used, and when each resets.
- When you reach a limit, the server answers 429 and the CLI says when to try again. A refused upload doesn't count.

## Development

```sh
cargo test                   # unit tests, and the program against a fake Heimdall server
cargo clippy --all-targets
cargo run -- --help
```

The code is in `src/`: `cli.rs` (flags), `commands.rs` (what each command prints, exit codes), `metadata.rs` (the upload document), `satdump.rs` (`product.cbor`), `api.rs` (HTTP, with uploads streamed from disk) and `config.rs`.

## Making a release

`.github/workflows/release.yml` runs when a version tag is pushed. The tag must match `version` in `Cargo.toml`:

```sh
# set version = "0.3.0" in Cargo.toml, then:
cargo check                 # updates Cargo.lock to match
git commit -am "Release 0.3.0"
git tag v0.3.0              # or a pre-release: v0.3.0-rc.1
git push origin main v0.3.0
```

The workflow then:

1. checks that the tag matches `Cargo.toml`;
2. runs `cargo fmt --check`, clippy and the tests; nothing is published if one fails;
3. builds the program for each platform. Linux builds are static (musl) and cross-compiled with [cargo-zigbuild](https://github.com/rust-cross/cargo-zigbuild). The builds the runner can run are checked to report the release version;
4. attaches the archives and `SHA256SUMS` to the GitHub release for the tag. Notes on which file to download are added. A pre-release is marked as such and isn't made "latest".

To rebuild an existing tag (for example after a failed run), use **Actions → Release → Run workflow** and enter the tag. The workflow needs no secrets: it uses the repository's `GITHUB_TOKEN`.
