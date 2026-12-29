# ![MusicDrawer](docs/assets/banner.jpg)

MusicDrawer is a self-hosted web app for organizing your music files. Use it to fill in missing tags, sort tracks into album folders, and find duplicate recordings. Once you have a workflow you like, you can run it automatically when new music arrives.

## Highlights

- **Batch tagging** — Fill in missing tags across multiple tracks using MusicBrainz, Discogs, QQ Music, and NetEase Cloud Music. Lock individual fields to preserve your edits.
- **Find artwork and lyrics** — Search for covers and lyrics independently, check the original source, and manage lyrics in multiple languages.
- **Organize albums** — Rename files and build album folders from tag templates, preserving multi-disc layouts and CUE sheets.
- **Review duplicates** — Compare file contents or decoded audio for exact matches. Use acoustic fingerprints to find the same recording across different encodings.
- **Automate routine work** — Combine reusable rules into scheduled or folder-triggered workflows. Track progress and inspect results for each file.

MusicDrawer scans files with the following extensions: `.mp3`, `.flac`, `.m4a`, `.ogg`, `.oga`, `.opus`, and `.wav`.

## Quick start with Docker

Run these commands from a directory where you want to keep the SQLite database. Replace `/path/to/music` with the absolute path to your music folder.

```sh
mkdir -p musicdrawer-data
docker run -d --name musicdrawer \
  --user "$(id -u):$(id -g)" \
  -p 127.0.0.1:3000:3000 \
  -v /path/to/music:/music \
  -v "$PWD/musicdrawer-data:/data" \
  ghcr.io/mxorbit/musicdrawer:v0.0.28
```

Open <http://127.0.0.1:3000> in your browser, choose a folder, and select **Scan this folder**. MusicDrawer reads tags, artwork, and lyrics in that folder and its subfolders. The scan leaves the files untouched. Tag edits, renames, moves, and deletions apply directly to the files in your mounted folder.

The container runs as your current user in this example. That user needs write access to the data directory and any music files or folders you want to modify.

## Other installation options

### Linux and macOS

Download and extract the archive for your platform from [Releases](https://github.com/MxOrbit/MusicDrawer/releases). Run the following command from the extracted directory so MusicDrawer can find the bundled web interface.

```sh
MUSIC_ROOT=/path/to/music ./musicdrawer
```

By default, the server listens on `127.0.0.1:3000` and creates `musicdrawer.db` in the working directory. For acoustic fingerprinting, install Chromaprint and make sure `fpcalc` is on your `PATH`. The Docker image already includes it.

### Helm

Install MusicDrawer on Kubernetes with Helm. This example uses an existing PersistentVolumeClaim named `music` in the release namespace.

```sh
helm install musicdrawer oci://ghcr.io/mxorbit/charts/musicdrawer \
  --version 0.0.28 \
  --set music.existingClaim=music
```

The chart creates a separate PVC for SQLite. The pod runs as UID and GID `10001` by default. See [chart values](charts/musicdrawer/values.yaml) for volume permissions, PostgreSQL, Ingress, and Gateway API settings.

## Configuration

MusicDrawer reads environment variables at startup.

| Variable | Description | Docker default |
| --- | --- | --- |
| `MUSIC_ROOT` | Root directory of your music collection | `/music` |
| `DATABASE_URL` | SQLite or PostgreSQL connection URL | `sqlite:///data/musicdrawer.db` |
| `BIND_ADDR` | HTTP listen address | `0.0.0.0:3000` |
| `STATIC_DIR` | Directory containing the web interface | `/app/web` |
| `JOB_HISTORY_RETENTION_DAYS` | Days to keep job history | `30` |
| `SOURCE_CACHE_TTL_DAYS` | Days to cache new metadata lookups | `30` |
| `FILE_BUSY_TIMEOUT_MINUTES` | Minutes to wait for another program to finish writing a file | `30` |

To enable Discogs, set `DISCOGS_TOKEN`. AcoustID lookups require both `ACOUSTID_API_KEY` and `ACOUSTID_USER_KEY`.

For remote access, configure authentication and TLS on your reverse proxy or gateway. Anyone with access to the web interface can modify or delete music files.

## License

[Apache License 2.0](LICENSE)
