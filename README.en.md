<div align="center">

# Gallery

**Self-Hosted Media Library & Artist Asset Manager Written in Pure Rust**

[![License: GPL-3.0](https://img.shields.io/badge/License-GPL--3.0-blue.svg)](LICENSE)
[![Platform: fnOS (Native FPK)](https://img.shields.io/badge/Platform-fnOS%20FPK-brightgreen.svg)](#deployment)
[![Backend: Pure Rust](https://img.shields.io/badge/Backend-Pure%20Rust%20%28Axum%29-orange.svg)](#project-structure)
[![Frontend: Web SPA](https://img.shields.io/badge/Frontend-Responsive%20SPA-blueviolet.svg)](#key-features)

[English](README.en.md) • [简体中文](README.md)

[Features](#key-features) • [Deployment](#deployment) • [Configuration](#configuration) • [AI Agent & API](#ai-agent--http-api) • [Building](#building--packaging) • [License](#license)

</div>

---

## Introduction

**Gallery** is a self-hosted media library designed for local illustration collections and creator portfolios. Powered by a pure-Rust backend (Axum + rusqlite + Tokio) with zero Python runtime dependencies and a framework-free responsive single-page web UI, it organizes media around **artists as top-level directories** and integrates multi-facet filtering, CCIP character recognition and cluster discovery, BLAKE3 content deduplication, rule-based folder archiving, creator subscriptions, and JDownloader netdisk dispatch.

---

## Key Features

- **Multi-Format Browsing & Studio Folio Aesthetics**
  - **Broad media support & reading modes**: Browse JPG/PNG/WebP/AVIF/HEIC/BMP images, inline GIF hover previews (with automatic aspect-ratio probing on load for unmeasured GIFs), and streamed MP4/WebM/MOV/MKV videos (4-tier hardware-aware `NVENC → QSV → VAAPI → CPU` `ffmpeg` HLS transcoding), alongside `.txt`/`.md`/`.html` text files, fast layer-free embedded thumbnail extraction for `.psd`/`.psb`/`.clip`/`.kra` source files, and sync/async `.7z` cold-storage compression; includes a comic/CBZ reader, Pixiv Ugoira player, and read-only OPDS 1.2 / 2.0 catalog.
  - **In-archive inspection & smart batch extraction**: Click ZIP/CBZ/RAR/7Z cards to inspect directory trees, file sizes, and streamed image previews on demand (bounded per-entry memory, with arrow-key navigation and index counters). Extract selected archives or all archives under an artist in one click (skipping passwordless `.7z` cold-storage archives by default while extracting `.zip`, `.rar`, and encrypted `.7z`, remembering `current_folder` vs `new_folder` preference, and repairing Shift-JIS/GBK mojibake filenames), with automatic password seeding and trial from sibling `.txt` notes, subscription posts/announcements, netdisk passcodes, and a manageable per-artist password list, plus automatic source recycling.
  - **Fluid views, 755k-scale virtualization & PWA**: Switch between `4:3 Full` and `3:4 Portrait` grids, an artist cover wall, and a high-density single-row list with windowed virtual scrolling for 755k+ item libraries, paired with warm-paper light mode, the ink-charcoal Studio Folio Dark palette, instant English/Chinese switching, and an installable PWA shell. The full-screen lightbox supports smooth pan/zoom, slideshow, mobile touch gestures, a 2–4 item side-by-side compare workbench, an AI prompt/EXIF metadata drawer, and SauceNAO/IQDB reverse image lookup; drag cards onto sidebar folders/tags, use `Shift + Click` range selection, toggle server-enforced SFW mode in the top bar, and undo safe actions from toasts.
- **Artist Partitioning, Metadata Search & Taxonomy**
  - **Per-artist & cross-artist browsing**: First-level subfolders under each media root map to artists, supporting both single-artist views and cross-artist `All Artists` browsing, collapsible folder trees with pinyin filtering, multi-tag AND queries, tag aliases and IP/work implications, 0–5 star ratings, resolution/aspect/size filters, saved Smart Views, and ordered virtual Pools.
  - **Fast batch tagging, FTS5 metadata & pinyin search**: Apply or remove tags via single selection, marquee drag-selection, or whole-folder actions (tags are case-sensitive identities and propagate across same-hash copies); parses PNG AI prompts (A1111/ComfyUI/NovelAI), EXIF, and `gallery-dl` sidecars into FTS5 full-text search; native pinyin matching and `Character names only` mode across artists, folders, and tags.
  - **Automatic link indexing**: Extracts web URLs, cloud-drive links, and passcodes from artist text files, and manages external creator profiles (Pixiv, Fanbox, Patreon, Twitter/X, Bilibili).
- **AI Character Recognition (CCIP), WD14 & Native MCP**
  - **Automatic hardware acceleration & cache isolation**: Enabled by default for both images and sampled video frames (with automatic fallback past black/white fade-in frames); isolates high-churn embeddings in cache-side `ml_embeddings.db` (keeping DB backups lean), prepares the CCIP model and CUDA runtime in the background after startup, and selects `CUDA → OpenVINO → CPU`; includes single-slot WD14 auto-tagging into a separate auto-tag table without overwriting manual tags.
  - **Reference library, candidate mining & cluster discovery**: Bind characters to their source work/IP (`series`) for filtering and search; extract reference embeddings from single-character works (pruning ≥0.95 near-duplicates and outliers), with background character import, manual reference uploads, and one-click `Discover candidates` plus an `Unverified only` review filter for individual or batch approval; includes a built-in Character Cluster Discovery workbench and APIs with dismissed/unknown cooldowns, known-character prefilter tagging, and visual cluster review.
  - **Native MCP server & human approval queue**: Exposes a pure-Rust Streamable HTTP `/mcp` server for external AI Agents where mutating tool calls enqueue persistent human approvals in the Maintenance Automation workbench.
- **Content-Hash Deduplication, Perceptual Stacks & Move Tracking**
  - **BLAKE3 deduplication & visual variant stacks**: Groups duplicate folders and files in the sidebar, and computes visual dHash/pHash fingerprints during hashing for similar-image lookup, variant Stacks, and quality-best cleanup.
  - **Automatic move reconciliation**: Relinks externally renamed or moved files via BLAKE3 hash and inode; same-artist moves preserve their tags automatically, while cross-artist conflicts route to Maintenance review.
- **Standardized Folder Archiving, Safety Primitives & Ops**
  - **Rule engine, archive audit undo & safe merge**: Uses an editable `Default` template (default `{year}/{date} {tags}`, deriving missing dates from filenames or Twitter/X snowflake posting dates). Fill missing tags/dates from the sidebar, archive/bundle/cross-artist move from the edit bar, review and undo archive execution batches (including `split_by_tag`) from Maintenance, safely preview and merge duplicate artists, resolve `date_conflict` plans inline, and preview library-wide naming-rule migrations.
  - **Transactional safety, dual-mode trash & ops insights**: Takes an automatic SQLite online backup before moving files; switches between native fnOS system trash and internal app trash with batch restore; includes a live SSE activity drawer, Prometheus `/metrics`, Webhook/Bark/Gotify/ntfy alerts, worker quiet hours & `HASH_MAX_MBPS` throttling, DB `quick_check` & staged atomic restore, SVG library insights, encrypted WebDAV/S3 remote backups, and JSONL plus read-only Eagle/Billfish/Hydrus metadata importers.
- **Subscriptions, Web Clipper & Multi-Source Bridges**
  - **Subscription sync, coverage calendar & RSS/mirrors**: Subscribe to creator profiles (including custom Kemono mirrors and RSS 2.0 / Atom 1.0 feeds) with round-based discovery, local folder reconciliation, resumable downloads, a 53-week coverage calendar, and cross-artist `All Works` filtering.
  - **Browser Web Clipper & dual download bridges**: Ships a zero-dependency Manifest V3 browser extension under [`extensions/web-clipper/`](extensions/web-clipper/README.md) with independent rotatable `clipper_token` auth and in-page duplicate badges, alongside the local JDownloader Event Scripter bridge and a native Rust `aria2` JSON-RPC 2.0 bridge.

> [!WARNING]
> **Network security**: Gallery listens on port `8899` and ships without built-in user authentication, so it fits a home or trusted LAN. For public access, add authentication through fnOS or an upstream reverse proxy (Nginx / Caddy).

---

## Deployment

### Method 1: fnOS Native FPK Package (Recommended)

Gallery ships as a native fnOS package (FPK) that runs a single Rust binary directly on the host, binding its port immediately on launch while completing initialization in the background, with `jemalloc` memory reclamation and a bundled `7zz` engine.

1. **Download & Install**: Download `gallery_<version>_x86_64.fpk` from [Releases](https://github.com/h-void/gallery/releases) (source builds also support `--arch arm64`) and install it manually via the fnOS App Center.
2. **Setup Wizard & Media Folders**: Select the media shares to manage and tune AI provider, scan interval, and backup defaults in the fnOS install/config wizard (supports `GALLERY_BASE_PATH` reverse-proxy subpaths and Unix Socket gateway mode).
3. **Launch & Scan**: Open `http://<NAS_IP>:8899/` and click **Scan All** to build the initial index.

Persistent application state is stored under `@appshare/gallery` (strictly separated from your media roots):

```text
@appshare/gallery/
├── data/      # Main database gallery.db, runtime logs/, online db-backups/, fallback recycle/
├── cache/     # Preview thumbnails, video frames, and HLS segments under transcode-cache/
└── models/    # AI character models, OpenVINO caches, and CUDA runtime caches
```

> [!TIP]
> **Offline Model Placement**: The CCIP model (`deepghs/ccip_onnx`) downloads automatically in the background after startup. For offline NAS setups, place the model manually at `gallery/models/character/ccip-caformer_b36-24/model_feat.onnx`.

---

### Method 2: Docker Deployment (NAS GUI / Local PC)

For Synology Container Manager, QNAP Container Station, UGOS, fnOS Docker, or Windows/Linux PCs, choose either workflow below:

#### Workflow A: One-Click Script Startup (Windows / Linux PC)

Requires Docker (with Docker Compose) and Python 3.10+ (standard library only):

1. **Configure mode & directories**: Edit `gallery.yml` with your inference mode (`cpu` / `gpu` / `cuda`) and local absolute media paths (use `/` on Windows; first-level subfolders under each path define artists):
   ```yaml
   模式: cpu
   目录:
     - D:/Pictures
     - E:/Art
   ```
2. **Start**: Double-click `start.cmd` on Windows or run `sh start.sh` on Linux, then open `http://localhost:8899/`.
3. **Common flags** (re-run the script anytime after editing `gallery.yml` to update mounts):
   - `start.cmd --writable` (or `sh start.sh --writable`): Enable media write access for recycle-bin deletions and folder archiving (omitting the flag restores read-only mode)
   - `start.cmd --pull` / `--build`: Pull the latest image / build from local source
   - `start.cmd --check`: Validate configuration without starting containers

#### Workflow B: NAS Graphical Interface (Docker Compose, No SSH)

1. **Pick a Compose file**:
   - `docker-compose.yml`: Universal file (CPU active by default, with inline comments for Intel iGPU and NVIDIA)
   - `docker-compose.gpu.yml`: Intel iGPU preset (preconfigured with `/dev/dri` passthrough)
   - `docker-compose.cuda.yml`: NVIDIA GPU preset (preconfigured with GPU reservations and CUDA image)
2. **Set media path**: Replace `/volume1/photo` under `volumes` with your actual NAS media directory path (or uncomment `GALLERY_MEDIA_DIR` in `.env`, where port `8899` and schedule intervals can also be customized).
3. **Deploy**: Start the Compose project in your NAS UI, open `http://<NAS_IP>:8899/`, and click **Scan All**.

| Mode | Hardware & Environment Requirements |
| :--- | :--- |
| `cpu` | Default mode; runs on CPU across all `x86_64` hosts. |
| `gpu` | Intel iGPU on native Linux (`/dev/dri` passthrough; on permission errors, check host GIDs via `stat -c '%g' /dev/dri/renderD128` or `getent group render video` and set `GALLERY_RENDER_GID` / `GALLERY_VIDEO_GID` in `.env`; not supported on Windows Docker Desktop). |
| `cuda` | NVIDIA GPU (requires host drivers + NVIDIA Container Toolkit on Linux, or WSL2 backend + compatible drivers on Windows Docker Desktop; image bundles CUDA 12.x / cuDNN 9.x libraries). |

> [!IMPORTANT]
> **Docker Data Safety & Permissions**
> - **Keep the data volume**: Database, logs, backups, caches, and AI models live in the `gallery-storage` volume (offline model path: `models/character/ccip-caformer_b36-24/model_feat.onnx`). Do not run `docker compose down -v` when upgrading or switching modes. Script users should also keep `.gallery-launcher` to preserve `/mediaN` directory slot mappings.
> - **Read-only media default**: Media folders mount read-only (`:ro`) by default. Remove `:ro` in Compose or pass `--writable` to the launcher script to enable recycle-bin and archive operations.
> - **7-Zip in Docker**: Official Docker images bundle standalone `7zz` (`/usr/local/bin/7zz`) for archive inspection, extraction, and `.7z` cold-storage archiving; custom builds can also point `GALLERY_7Z_PATH` to an external 7-Zip binary.

---

## Configuration

Most deployments need no manual tuning. In Docker, customize settings via `.env` or Compose environment variables. The native fnOS FPK has no generic environment editor (`TRIM_*` variables are injected by fnOS and other defaults live in `fnpack/cmd/main`).

| Variable | Default | Description |
| :--- | :--- | :--- |
| `CHARACTER_RECOGNITION_ENABLED` | `1` | Enable AI character recognition (`1` on / `0` off). |
| `CHARACTER_RECOGNITION_PROVIDER` | `auto` | Inference provider (`auto` selects `CUDA → OpenVINO → CPU`; Docker presets set `cpu`, `openvino`, or `cuda`). |
| `CHARACTER_ALLOW_CPU_FALLBACK` | `1` | Fall back to CPU when GPU initialization fails (`0` disables). |
| `ONNXRUNTIME_AUTO_DOWNLOAD` | `1` | Auto-download missing CCIP model and CUDA runtime in the background after startup (`0` disables for offline installs). |
| `CHARACTER_MODEL_IDLE_TIMEOUT_SECONDS` | `600` | Unload the AI model after N idle seconds (`0` keeps it resident). |
| `SCAN_INTERVAL` | `21600` | Scheduled full-scan interval in seconds (default 6 hours; `0` disables). |
| `HASH_INTERVAL` | `30` | Background content-hash poll interval in seconds. |
| `DB_BACKUP_INTERVAL` | `43200` | Automatic SQLite online backup interval in seconds (default 12 hours). |
| `DB_BACKUP_RETENTION` | `8` | Maximum number of retained backup snapshots. |

---

## AI Agent & HTTP API

Gallery exposes a complete HTTP REST API plus a native Streamable HTTP MCP server (`/mcp`, with persistent human approval gating on mutating tools) and ships with [`docs/API_USAGE.md`](docs/API_USAGE.md), an operational playbook written for multimodal and coding AI Agents. Point your Agent to [`docs/API_USAGE.md`](docs/API_USAGE.md) as context or connect it directly to `/mcp` so it can autonomously inspect artist portfolios, test passwords and unpack archives, deduplicate via BLAKE3 and perceptual hashes, run multimodal character clustering and tagging, execute folder archiving, and dispatch downloads under built-in approval guardrails.

---

## Building & Packaging

Cross-compiling the Linux `x86_64` binary and packaging the fnOS FPK on Windows requires **WSL 2** with **Podman** and the official [`fnpack-1.2.3-windows-amd64.exe`](https://static2.fnnas.com/fnpack/fnpack-1.2.3-windows-amd64) placed in `output/fnpack/`:

```powershell
# Cross-compile the Linux Rust runtime and package the validated FPK
python tools/build_release.py --fnpack .\output\fnpack\fnpack-1.2.3-windows-amd64.exe

# Compile the Linux Rust binary only (outputs output/rust/gallery-accel)
python tools/build_rust_accel.py
```

---

## Project Structure

```text
gallery/
├── rust/gallery_accel/   # Pure-Rust backend: Axum HTTP/MCP/OPDS API, SQLite pool, scan/hash workers, CCIP/WD14 & bridges
├── app/static/           # Responsive web SPA: HTML5/PWA shell, 4-layer CSS design system, and native ES modules (GALLERY_BASE_PATH ready)
├── extensions/web-clipper/ # Zero-dependency Manifest V3 Web Clipper extension (rotatable clipper_token + duplicate badge)
├── fnpack/               # fnOS native package manifest (package.json), install/config wizard (wizard/), lifecycle scripts (cmd/main) & privileges
├── Dockerfile            # Pure-Rust Docker image build definition (with VAAPI drivers; Dockerfile.cuda for CUDA variant)
├── docker-compose.yml    # Docker Compose configuration (with .gpu.yml, .cuda.yml, .env, gallery.yml, start.cmd, and start.sh)
├── docs/API_USAGE.md     # AI-Agent HTTP REST API operational playbook and core route reference
└── tools/                # Build pipelines (x86_64/arm64), FPK packager, local launcher, and public-release generator
```

---

## License

Licensed under the [GNU General Public License v3.0 only](LICENSE) (`GPL-3.0-only`). Copyright (C) 2026 h-void. Redistributing this project or modified derivatives requires providing corresponding source code under `GPL-3.0-only`.

Third-party license notices for ONNX Runtime, OpenVINO, 7-Zip (`7zz`, © Igor Pavlov, LGPL-2.1+), and Rust crates distributed with the FPK package or Docker images are located in `fnpack/app/licenses/`.
