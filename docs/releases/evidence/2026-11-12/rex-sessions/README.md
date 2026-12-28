# Historical Rex session smoke evidence

These are selected receipts from the feature checkpoint `6881bc4`, before
integration with `origin/main` at `ba43d2e`. They do **not** verify the merged
source. The [integration ledger](INTEGRATION.md) records completed post-merge
checks, the retained workspace-test failure and successful rerun, completed
integration runtime gates, and remaining gates separately. It does not
upgrade these historical runtime claims.
The date is the local run date, America/Toronto; some logs use November 13 UTC.

The GPU viewer used SHA-256
`a0c363aafc1996c0425d7ad736d171cac7d1d2d5cc566efd25b5705f906e7ae9`.
Individual receipts record the other binary and harness hashes. The remote
host was rebuilt separately, so its result and source-archive hashes take
precedence over assuming every artifact was built from identical bytes.
Its [provenance receipt](https://github.com/Trav55555/ultty/blob/4016bed5f671133631239159bc6c6fc623a9117a/docs/releases/evidence/2026-11-12/rex-sessions/devbox-ssh-02/provenance.json) records those inputs.
[files.json](https://github.com/Trav55555/ultty/blob/4016bed5f671133631239159bc6c6fc623a9117a/docs/releases/evidence/2026-11-12/rex-sessions/files.json) hashes the copied evidence files.

| Gate | Evidence | What it establishes |
|---|---|---|
| Local persistent viewer | [receipt](https://github.com/Trav55555/ultty/blob/4016bed5f671133631239159bc6c6fc623a9117a/docs/releases/evidence/2026-11-12/rex-sessions/viewer-05/receipt.json), [driver](https://github.com/Trav55555/ultty/blob/4016bed5f671133631239159bc6c6fc623a9117a/docs/releases/evidence/2026-11-12/rex-sessions/viewer-05/driver.log), [initial image](https://github.com/Trav55555/ultty/blob/4016bed5f671133631239159bc6c6fc623a9117a/docs/releases/evidence/2026-11-12/rex-sessions/viewer-05/first.png), [reattached image](https://github.com/Trav55555/ultty/blob/4016bed5f671133631239159bc6c6fc623a9117a/docs/releases/evidence/2026-11-12/rex-sessions/viewer-05/reattached.png) | A key plus a 12-key burst reaches count 13; closing or killing the viewer preserves owner, child and native session; observer input is refused; reattachment restores the model. |
| Real devbox SSH | [result](https://github.com/Trav55555/ultty/blob/4016bed5f671133631239159bc6c6fc623a9117a/docs/releases/evidence/2026-11-12/rex-sessions/devbox-ssh-02/result.json), [image](https://github.com/Trav55555/ultty/blob/4016bed5f671133631239159bc6c6fc623a9117a/docs/releases/evidence/2026-11-12/rex-sessions/devbox-ssh-02/remote-counter.png), [viewer log](https://github.com/Trav55555/ultty/blob/4016bed5f671133631239159bc6c6fc623a9117a/docs/releases/evidence/2026-11-12/rex-sessions/devbox-ssh-02/gui.log), [cleanup](https://github.com/Trav55555/ultty/blob/4016bed5f671133631239159bc6c6fc623a9117a/docs/releases/evidence/2026-11-12/rex-sessions/devbox-ssh-02/cleanup.log) | Real SSH transport, framed helper replay, retained hidden native state, rendered remote counter, and cleanup of the owned test host. This run used the devbox DNS/public SSH path. Tailscale was absent. |
| Existing App native splits | [log](https://github.com/Trav55555/ultty/blob/4016bed5f671133631239159bc6c6fc623a9117a/docs/releases/evidence/2026-11-12/rex-sessions/app-smokes/native-split.log), [image](https://github.com/Trav55555/ultty/blob/4016bed5f671133631239159bc6c6fc623a9117a/docs/releases/evidence/2026-11-12/rex-sessions/app-smokes/split.png) | Pane-sized native layout, keyboard input, resize, rendered ink and independent in-band panes. |
| Existing App inline surfaces | [log](https://github.com/Trav55555/ultty/blob/4016bed5f671133631239159bc6c6fc623a9117a/docs/releases/evidence/2026-11-12/rex-sessions/app-smokes/inline-surface.log), [placed](https://github.com/Trav55555/ultty/blob/4016bed5f671133631239159bc6c6fc623a9117a/docs/releases/evidence/2026-11-12/rex-sessions/app-smokes/inline-placed.png), [scrolled](https://github.com/Trav55555/ultty/blob/4016bed5f671133631239159bc6c6fc623a9117a/docs/releases/evidence/2026-11-12/rex-sessions/app-smokes/inline-shifted.png), [siblings](https://github.com/Trav55555/ultty/blob/4016bed5f671133631239159bc6c6fc623a9117a/docs/releases/evidence/2026-11-12/rex-sessions/app-smokes/inline-split.png) | Placement, offscreen hiding/restoration, linewise scrolling, copy text and sibling surface survival. |
| Existing App control | [result](https://github.com/Trav55555/ultty/blob/4016bed5f671133631239159bc6c6fc623a9117a/docs/releases/evidence/2026-11-12/rex-sessions/app-smokes/control-result.json), [semantic result](https://github.com/Trav55555/ultty/blob/4016bed5f671133631239159bc6c6fc623a9117a/docs/releases/evidence/2026-11-12/rex-sessions/app-smokes/semantic-result.json), [log](https://github.com/Trav55555/ultty/blob/4016bed5f671133631239159bc6c6fc623a9117a/docs/releases/evidence/2026-11-12/rex-sessions/app-smokes/control.log) | Status, fenced shell commands, retained jobs, subscription replay, layout, bounded input, Rust/Luau action acknowledgements, ANSI parity and an unknown timeout that later applies without retry. |

[The App smoke summary](https://github.com/Trav55555/ultty/blob/4016bed5f671133631239159bc6c6fc623a9117a/docs/releases/evidence/2026-11-12/rex-sessions/app-smokes/result.json) and
[binary manifest](https://github.com/Trav55555/ultty/blob/4016bed5f671133631239159bc6c6fc623a9117a/docs/releases/evidence/2026-11-12/rex-sessions/app-smokes/binary-manifest.json) identify the frozen binaries.
Absolute paths in receipts identify original local artifacts and are not
required to inspect this package. Large terminal snapshots, raw RPC bodies,
full configurations, credentials and token files are deliberately omitted.

The local viewer used private Xvfb and Mesa software Vulkan. Its graceful
close requests completed in 82 ms and 27 ms. The inline smoke's existing
cleanup kills the GUI and Xvfb concurrently, which produced an X11 teardown
panic after its assertions passed. That smoke establishes its functional
assertions, not graceful shutdown. The separate viewer lifecycle gate covers
graceful close.

RSS and one-second CPU samples in the local viewer receipt characterize one
local run. They do not establish a performance improvement, production sizing,
cross-platform support or network resilience. The later
[Tailscale runtime result](https://github.com/Trav55555/ultty/blob/4016bed5f671133631239159bc6c6fc623a9117a/docs/releases/evidence/2026-11-12/rex-sessions/integration/tailnet/result.json) and
[route/cleanup receipt](https://github.com/Trav55555/ultty/blob/4016bed5f671133631239159bc6c6fc623a9117a/docs/releases/evidence/2026-11-12/rex-sessions/integration/tailnet/route-cleanup.json) are recorded
separately in the integration ledger, with their own source and binary scope.
