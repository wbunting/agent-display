# `tab show`: viewer size and HiDPI

`agent-display tab show TAB` hands one tab to a human over VNC. Each
`tab open` tab sits alone on its own headless output (`HEADLESS-N`), which
starts at the main output's size (`start --size`, 1920x1080 by default).
Before this change the viewer was a wayvnc with `--disable-resizing`, so a
human on a 5K monitor (5120x2880, Hyprland scale 2) saw the 1920x1080 tab
1:1 in the middle of a maximised TigerVNC window: about 37% of the width,
grey borders, and browser text half the size of their own apps.

Two separate problems:

- **Pixel size**: the remote desktop should be as big as the viewer's window.
- **Legibility**: on a HiDPI monitor an X11 viewer under Hyprland
  (`xwayland:force_zero_scaling`) shows remote pixels 1:1 on physical
  pixels. A page rendered at scale 1 is then half the size of the user's own
  scale-2 apps, however big the desktop is. The remote output needs scale 2
  too. RFB carries no DPI, so the viewer can't say which scale it has.

## What `tab show` does now

```
agent-display tab show TAB                         # interactive: follows the viewer's window
agent-display tab show TAB --scale 2               # same, always scale 2
agent-display tab show TAB --size 5120x2880        # fixed size (scale auto: 2 here)
agent-display tab show TAB --size 2560x1440 --scale 1.5
agent-display tab show TAB --no-resize             # keep the current size (as before)
agent-display tab show TAB --view-only             # never resizes
```

- **Interactive views follow the viewer's window.** TigerVNC's
  `RemoteResize` (on by default) asks for its window's size on connect, when
  it is maximised and when it is resized. Only that tab's output changes,
  within 640x480 to 7680x4320. The page reflows to the window, and the
  browser's own UI is sized for it too.
- **Scale auto**: 1, but 2 once the viewer asks for at least 2880x1620
  pixels (a maximised or tiled viewer on a 4K or 5K monitor). Once 2, the
  view keeps 2 even if the window then shrinks, so the page doesn't halve in
  size halfway through. An ultrawide 5120x1440 or a 2560x1440 window stays at
  1. At integer scales the size is rounded down to whole logical pixels. Use
  `--scale N` (1 to 4, steps of 0.25) when auto guesses wrong, for example
  for a 4K monitor run at scale 1.
- **Fixed sizes**: `--size WxH` sets the output for the view and ignores the
  viewer's requests. `--view-only` and `--no-resize` keep the current size:
  a view-only human can't drive the tab, so an agent still is, and its
  viewport shouldn't change under it.
- **Back afterwards**: when the viewer ends (the human disconnects,
  `--timeout`, `tab unshow`, the end of a waiting `show`), the output gets
  its size and scale back, so the agent continues with the viewport it had.
- `tab show` prints `"resize"`, and the output's current `"size"` and
  `"scale"`. A second `show` of a shown tab that asks for different size
  options (`--size`, `--scale`, `--no-resize`) is refused, the same way a
  different `--view-only` is. Without them it reuses the running viewer.
- `status` prints a scaled output as
  `HEADLESS-N 5120x2880 scale 2 (2560x1440 logical)`.
- The shared `view` (HEADLESS-1, loopback TCP) is unchanged: fixed size,
  `--disable-resizing`.

Nothing here looks at the user's monitors or desktop session. The size
comes from the viewer itself, over the VNC connection, so it works the same
for a viewer on another machine (via an SSH-forwarded socket, for example).

## How

### Why not wayvnc's own resizing

Without `--disable-resizing`, wayvnc 0.10 applies a client's
`SetDesktopSize` through `wlr-output-management`
(`wlr_output_manager_resize_output`). It sets the custom mode and also sets
the output's **position to 0,0**. On the agent display that is HEADLESS-1's
place. The tab output would overlap the shared output, and pointer events
(the human's, through wayvnc's virtual pointer, and other agents'
`click --at`) in the overlap could land on another agent's window. wayvnc
also has no bounds and can't set a scale.

### The proxy

The viewer unit's main process is `agent-display vnc-proxy` (internal,
`src/vnc_proxy.rs`):

```
timeout ... agent-display vnc-proxy --output HEADLESS-N --unix-socket vnc/HEADLESS-N.sock \
    --upstream vnc/HEADLESS-N.inner [--resize] [--size WxH] --scale auto|N -- \
  wayvnc --disable-resizing ... --unix-socket vnc/HEADLESS-N.inner
```

- wayvnc listens on an inner socket and keeps `--disable-resizing`. The
  proxy listens on the socket `show` prints and relays each connection.
- Client to server, it parses message lengths (RFB 3.3/3.7/3.8, security
  type None, which is all wayvnc offers with an empty config). Every byte is
  forwarded unchanged. After a `SetDesktopSize` has been forwarded, wayvnc
  answers it "prohibited". TigerVNC needs that answer: it sends no new
  request while one is pending. The proxy then runs
  `output HEADLESS-N mode --custom WxH scale S` over sway IPC: only its own
  output, never a position, and never HEADLESS-1 (refused at startup). wayvnc
  sees the new mode and tells every client the new size (a server-initiated
  ExtendedDesktopSize).
- Anything the parser doesn't know makes it relay the rest of that
  connection unparsed. Resizing then stops for that connection; nothing else
  changes.
- **The announcement.** TigerVNC compares its window with the desktop only
  when its first update ends, when its window is resized, and after a
  successful resize. It sends a request only once the server has said it
  takes `SetDesktopSize` (ExtendedDesktopSize support), which neatvnc says in
  its first real update: too late at the end of that update for a viewer
  whose window was already tiled or maximised. Such a viewer (the usual case
  under a tiling compositor) never asked, and stayed at 1920x1080 in the
  middle of its window. So for a resizing view, if the client's
  `SetEncodings` lists ExtendedDesktopSize, the proxy sends it one empty
  `FramebufferUpdate` with an ExtendedDesktopSize rect (server-initiated,
  the current size) before forwarding its first `FramebufferUpdateRequest`.
  No server update can be under way then. Up to that point the proxy also
  parses the server's stream (handshake, ServerInit, cut text, fences), and
  writes each server message whole while holding the client-side lock, so
  the announcement lands between two messages. From the first real update
  on, the server stream is relayed unparsed.
- **The end.** When the last client leaves, the proxy removes the public
  socket at once. wayvnc then exits (`--exit-on-disconnect`), and the proxy
  restores the output and exits. On SIGTERM (`tab unshow`, the `timeout`
  wrapper at `--timeout`, a stopping display) it stops wayvnc and restores.
  wayvnc gets `PR_SET_PDEATHSIG`, so a SIGKILLed proxy takes it along; only
  then does the output keep its view size (until the tab closes). A `show`
  that finds a running viewer without its socket (one that is ending) waits
  up to ~2 s for its unit to stop, then starts a new viewer.

### Fixed slots for tab outputs

sway places outputs without a position left to right. When a shown tab's
output grew, every later tab output moved along. For a moment the moving
windows overlapped the grown output, and a tab in the same browser briefly
took its scale: Chromium reported `devicePixelRatio` 2 for a tab on a
scale-1 output for under 100 ms. `tab open` now puts HEADLESS-N at
x = 8192 · N. That is wider than any output can be (7680 pixels, scale ≥ 1),
so a resize moves and overlaps nothing. HEADLESS-1 stays at 0,0. Outputs
made by an older binary keep sway's automatic placement until they close.

### Chromium

Chromium 155 on Wayland scales each window by the output it is on. Changing
one tab output's scale leaves the other tabs of the same browser at
`devicePixelRatio` 1: sampled about 1000 times during a resize in
`tests/e2e/resize.sh`, and checked by hand with scale and mode changes on
neighbouring outputs.

## Verification

`tests/e2e/resize.sh` runs a separate agent-display in a nested
`systemd --user` (`tests/e2e/lib.sh`), so the live display, browsers and
viewers are never touched (the script checks the live units' PIDs and start
times before and after). It uses `tests/e2e/rfb.py` (a headless RFB client,
now with `--resize W H`) and, when installed, the real TigerVNC inside a
second, throwaway headless sway with Xwayland at 5120x2880 scale 1 (what an
X11 viewer sees on a 5K monitor under Hyprland with zero scaling). Its
tiled window drives RemoteResize. It checks:

- A 5120x2846 request: only the shown tab's output becomes 5120x2846 at
  scale 2; HEADLESS-1 and the other tab output keep their mode, scale and
  position; no outputs overlap. The page is at `devicePixelRatio` 2 with a
  2560 CSS px viewport. The other tab's `devicePixelRatio` stays 1 in every
  sample. A viewer click at pixel (1000,600) lands in the shown tab at CSS
  x=500, and the other tab gets no click. The viewer gets "prohibited" and
  then the server-initiated 5120x2846.
- Sticky scale (5K, then 1601x1001 becomes 1600x1000 at scale 2), the
  640x480 minimum, a 1440p window at scale 1.
- `--view-only`: requests refused, size unchanged. `--size 2560x1440
  --scale 2`: applied, requests ignored, the viewer sees 2560x1440.
  `--size 3000x2000` (auto: 2). Size and scale come back after a disconnect
  and after `tab unshow`.
- TigerVNC 1.16.2: its tiled 5120x2880 window gets a 5120x2880, scale-2
  output on connect (`Requesting framebuffer resize from 1920x1080 to
  5120x2880`). Made floating at 2400x1300, the output follows and keeps scale
  2. Closing it restores 1920x1080 scale 1. Screenshots of the viewer's
  screen are in the evidence directory.

`tests/e2e/phase0.sh` (all existing `tab show` behaviour, now through the
proxy) also passes.

Not verified: a viewer on a real 5K monitor in the user's own session (by
design, agents don't open viewers there). The TigerVNC run above uses the
same TigerVNC build and the same pixel geometry in a headless X server.
Viewers other than TigerVNC aren't tested. A viewer that never sends
`SetDesktopSize` (RemoteResize off, some clients) keeps the tab's size: use
`--size` (and `--scale`).
