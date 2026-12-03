# Changelog

Each version's section here becomes the notes of its GitHub Release.

## v0.4.0

A major security, reliability, and frontend hardening release across the entire
stack — plus ONVIF and UI fixes found on real cameras.

- **Security**
  - Stored camera credentials are only reused when the stream host and port
    still match the saved camera; ONVIF URL credentials are stripped and
    encrypted instead of saved in plain text.
  - Viewer accounts can no longer read admin-only settings (`webhook_url`),
    export target configs, or server logs — while still being able to mark
    their own notifications read/unread.
  - WebSocket connections validate `Origin` against `Host`, enforce per-user
    connection caps, and disconnect immediately when a session is revoked,
    logged out, or disabled (with periodic DB checks).
  - Argon2id login verification runs off the Tokio worker pool with per-IP
    concurrency throttling, bounded rate-limiter storage, and strict
    `X-Forwarded-For`/`X-Forwarded-Proto` handling (`get_all`, canonical IPv4).
  - Hardened ONVIF HTTP requests against CRLF header injection, disabled
    outbound redirects with explicit timeouts, blocked WebDAV/S3 path
    traversal, zeroized master-key material with atomic `0600` writes,
    bounded `.wgbackup` restore archives, and added HTTP security headers
    (`X-Content-Type-Options`, `X-Frame-Options`, `Referrer-Policy`).
- **Crash prevention & footage protection**
  - Guarded panic-on-abort paths across URL parsing, export error parsing,
    MP4/NAL/box readers, motion allocator/analyzer, thumbnails, metrics, and
    browser clipboard/settings/export UI (including plain-HTTP LAN installs).
  - When a recording disk fills up, clips finalize in place instead of being
    discarded during `faststart`, retention is triggered immediately, and
    stale `.partial/` files are cleaned up.
  - Closed the live-playback vs. `faststart` race, preserved early-ended
    recording error messages, clamped RFC 9110 suffix byte ranges, and
    refreshed browser cookies on sliding session expiry.
  - Wired `SecurityAlert` notifications so failed camera login alerts reach
    in-app notifications and webhooks.
- **Database, concurrency & media**
  - Fixed PostgreSQL pool deadlocks and query storms in bulk event actions,
    locked clip protection against concurrent deletion, moved file unlinks
    outside DB transactions, wrapped arm/disarm in a transaction, and added
    missing database indexes (migration `0017`).
  - Stopped orphaned continuous/scheduled recordings on mode change, disable,
    or delete; ordered graceful shutdown so no new clips start mid-stop.
  - Added hard RAM/frame caps and refcounted release to `Preroll` buffers.
  - Made software motion analysis non-blocking on Tokio workers and removed
    redundant per-frame status reports.
  - Fixed export startup duplicate-upload and cancellation races.
  - Added RTSP open/stall timeouts, shared session teardown, fixed
    `AUDIO_TRIAL` recovery, and fixed keepalive `OPTIONS`/`SET_PARAMETER`
    oscillation in `vendor/retina`.
- **ONVIF & cameras**
  - Test ONVIF checks live event delivery without consuming a second
    subscription slot; the ONVIF watcher retries failed pulls on the same
    subscription before re-subscribing, bounds unsubscribe on shutdown, and
    parses chunked HTTP responses properly.
  - Connection tests use the port from the configured main stream URL instead
    of always assuming 554.
- **Live View & Web UI**
  - Eliminated permanent WASM `Closure::forget()` leaks in WebSocket push,
    visibility observers, and leave guards; cleaned up MSE event listeners,
    bounded frame queues, and re-muted pooled `<video>` elements on release.
  - Stopped remounting the Live View `<Grid>` every 5 seconds and `<CameraCard>`
    on every status tick, keeping audio state, drag-and-drop, and open menus
    intact.
  - Menus near the bottom of the window open upwards and scroll when taller
    than the viewport; PTZ buttons release cleanly on `pointercancel`, `blur`,
    unmount, and keyboard controls; fixed Escape/Arrow/zoom hotkey guards.
  - Hardened HTTP GET deduplication against cancelled requests and concurrent
    mutations, completed missing query invalidations, gated `mod mock` out of
    live WASM builds, and deduplicated CSS rules.
- **Operations, Docker, systemd & CI**
  - Added default non-root `USER` in Docker, percent-encoded DB passwords and
    `0700` permissions on `config`/`state` in `setup.sh`, tightened
    `ProtectHome=yes` in systemd, added HSTS + security headers in nginx,
    enforced `cargo clippy -- -D warnings` with SHA-pinned Actions in CI,
    and fixed `xtask` `HEAD`, dotted SPA routes, and chunked/WS proxying.

Upgrading: install over v0.3.0 as usual; database migration `0017` runs
automatically when the service starts.

## v0.3.0

Much lighter on the network and the CPU, tested with 40 cameras, and a
round of fixes found by that test.

- **Main stream only when needed** — cameras are watched on their substream
  (always on, cheap); the main stream opens only for a full-screen view or a
  recording, including when motion starts one. With 40 idle cameras: network
  in ~85 % lower, CPU from ~15 % to ~3 %, memory from ~300 MB to ~20 MB.
  A camera with only one stream uses one connection for everything.
- **Motion detection only where you choose** — new cameras start with it off;
  arming turns it on. A camera whose stream has B-frames gets a clear reason
  (turn off Smart Codec / H.264+) instead of a decoder error.
- **Recordings** — a clip left running when a camera is disarmed or its
  settings are saved now ends properly (it recorded until a restart).
- **Notifications** — cameras going offline or back online together make one
  notification ("12 cameras are back online"), not one per camera.
- **Health** — the same problem on many cameras is said once; network traffic
  is counted once (it was doubled or tripled by Docker bridges and tunnels);
  a backlog of exports that doesn't drain is shown.
- **Exports** — WebDAV is now tested against a real Nextcloud. An upload that
  hasn't started 24 h after it was queued is skipped, so it can't keep
  retention from freeing space. Google Drive and Dropbox are dropped from the
  plan: S3 and WebDAV cover it.
- **Cameras** — host, stream and ONVIF addresses are checked properly on the
  server; names and descriptions have length limits; "Add camera" lives in
  Settings → Cameras.
- **Live View** — no longer freezes the browser when there are no cameras.
- **Updates** — the web app reloads itself after an update (no hard refresh).
- **Command line** — a command run without sudo says it can't read the
  configuration, instead of "DATABASE_URL is not set".

Upgrading: install over v0.2.0 as usual; the database is updated when the
service starts. New cameras start with motion detection off; existing ones
keep their settings.

## v0.2.0

Armed mode, event dots on the timeline, HEVC, and a long list of fixes that
make Watchgrid say what is really going on.

- **Armed mode** — a lock in the header, next to the bell, on every page.
  Arm all cameras or just the ones you pick: they detect motion themselves
  and record on it. Disarm puts each camera back as it was (changes made by
  hand in between stay).
- **Motion** — Watchgrid's own detection is now the recommended source and
  the default for new cameras (on the substream); it works the same with
  every camera. ONVIF events stay optional, and while a camera's events
  don't arrive, software detection stands in. The Motion tab says whether
  detection really works.
- **Timeline** — events are dots on each camera's row, coloured by kind;
  a click plays from just before the event. Clicking a clip plays that clip;
  clips start quickly and the player says when it is loading or why it can't.
- **HEVC / H.265** — live view and recordings without transcoding (where
  the browser can play HEVC).
- **Events and recordings** — select many, or "select all N matching", to
  protect or delete; pages instead of endless lists; still images for
  events; one motion is one event instead of many short ones; deleting a
  recording also removes its events; an event without video has its own page.
- **Notifications** — a Notifications page with filters, read/unread per
  user, a test button, motion notifications chosen per camera, webhooks over
  HTTPS.
- **Exports** — failed uploads retry by themselves and can be cancelled;
  destinations can be edited and are checked live; deletions wait for
  uploads in progress.
- **Storage and retention** — retention in one place, with a preview of what
  would be deleted before you save, a separate rule for event history, and a
  projection based on how fast you actually record.
- **Recording** — recordings recover when internal messages are missed; a
  clip that fails while motion continues starts again.
- **Cameras** — "Add camera" lives in Settings → Cameras. PTZ says why when
  the camera doesn't answer. ONVIF: HTTP Digest login, and a refused login
  says why (no password saved, clock, wrong password).
- **Live view** — the grid and the camera's Live tab fill the page; controls
  and saved positions sit on the video.
- **Dashboard and health** — real totals, problems first, NVR health per
  component.
- **Operations** — backup and restore are command-line only (nothing in the
  web UI); restore checks the backup first and changes nothing if it fails.
  Stopping or upgrading the service releases the cameras' event
  subscriptions. The README lists system requirements.

Upgrading: install over v0.1.0 as usual; the database is updated when the
service starts.

## v0.1.0

First public release.

- **Live view** — grid (1 / 2×2 / 3×3 / 4×4) and single camera, fullscreen
  wall, snapshots, camera audio (G.711 played as Opus).
- **PTZ** — pan / tilt arrows and presets for ONVIF cameras that move.
- **Recording** — continuous, scheduled, on events (pre- and post-record) or
  manual, with audio; per-camera retention; clips play while they are still
  being recorded.
- **Playback** — DVR-style: click the timeline to play a camera from that
  moment, clip after clip.
- **Motion** — ONVIF events (motion, person, vehicle) or software detection
  on the substream, with sensitivity and drawn zones.
- **Events** — timeline, filters, in-app and webhook notifications.
  Protecting an event also keeps its clip; deleting an event keeps the video,
  which has its own delete in Recordings.
- **Exports** — download, or upload to S3-compatible storage or
  Nextcloud/WebDAV, by hand or automatically.
- **Operations** — static binary, PostgreSQL, daily one-file backups and
  restore, HTTPS behind a reverse proxy, user management from the command line.
