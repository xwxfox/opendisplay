# OpenDisplay: native Apple Pencil on Linux + niri virtual output

Branch: `feat/linux-pencil`
Upstream: https://github.com/peetzweg/opendisplay
Local niri test build: `/home/jay/projects/niri-virtual` (PR #3800, see below)

## Status (2026-12-10)

Implemented on this branch:

- `linux/crates/od-sender/src/pen.rs`: uinput virtual pen `OpenDisplay Pen`
  (`ABS_X/Y`, `ABS_PRESSURE`, `ABS_TILT_X/Y`, `ABS_DISTANCE`, `BTN_TOOL_PEN`,
  `BTN_TOUCH`, `BTN_STYLUS[2]`, `INPUT_PROP_DIRECT`), the Mac tilt vector,
  hover/down/move/up/proximity state machine, and the layout-to-device map.
  Wired into the Wayland injector (`wayland/input.rs`, `wayland/display.rs`)
  and the X11 injector (`backend/x11/input.rs`); `InputSink::proximity` and
  the session's `SenderAction::Proximity` route are added.
- `linux/crates/od-sender/src/backend/niri/`: virtual outputs over the niri
  IPC (`CreateVirtualOutput`, `RemoveVirtualOutput`, `Output` scale/position/
  custom mode), stale-output cleanup, drift probe, detection, `doctor`,
  `--backend niri`, and `dev pen`.
- `70-opendisplay-uinput.rules` in the Arch package, tarball installer and
  release tarball; a `pen` line in `od-sender doctor`.
- Docs: `linux/README.md` and `content/docs/linux/{desktops,install,index,troubleshooting}.md`.

Verified:

- `cargo test -p od-sender`: 235 tests pass, including the real uinput device
  test on this host (`/dev/uinput` is writable). udev classifies the device
  `ID_INPUT_TABLET=1`, `ID_INPUT_WIDTH_MM=300`, `ID_INPUT_HEIGHT_MM=225` for
  a 4:3 output; `device/properties` has the `INPUT_PROP_DIRECT` bit.
- niri IPC wire shapes against the patched headless build (create at
  2732x2048 @120, scale, position, custom mode, remove, "already exists",
  "not found"); requests/replies are locked by unit tests.
- `linux/testbench/niri-smoke.sh` passes end to end against the patched niri:

  ```sh
  NIRI_BIN=/home/jay/projects/niri-virtual/target/release/niri \
  OD_RECEIVER=target/release/od-receiver \
    testbench/niri-smoke.sh target/release/od-sender /tmp/opencode/niri-smoke-logs
  ```

  It logs `virtual display od-92aa1d = 2732x2048 @120 scale 2 at 1920,0`,
  captures/encodes 30/30 frames, the receiver sees `streamConfig h264
  2732x2048`, the cursor side channel goes live, the output is gone after the
  sender exits, `kill -9` leaves it and `clean` removes it, and the pen
  device appears and is removed. A `dev smoke --resize 2048x2732` also
  reconfigures in place to portrait.
- The headless niri runs without a logind seat, so it cannot open the uinput
  event node; the pen is therefore checked at the kernel/udev level and via
  `dev pen`, not delivered to a drawing app. The running user session's niri
  did open the device (observed fd for the uinput node). One real iPad stroke
  test in Krita/Xournal++ on the user's session is still outstanding.

Known limits:

- The pen map is computed when the display opens. A user who moves the
  virtual output mid-session keeps the old map until the display is rebuilt;
  the pen follows a compositor-wide tablet `map-to-output` rule instead of the
  automatic layout mapping.
- KDE and GNOME input sinks do not map pencil events (their input APIs carry
  no pressure).
- Pinch-to-zoom remains out of scope: the `Touch` protocol is single-point.

## Goal

1. Make the OpenDisplay Linux sender consume the Apple Pencil events the iPad already sends:
   pressure, tilt, hover, eraser proximity, pen vs finger.
2. Add a niri backend that creates and streams a virtual output at the receiver's native
   resolution, so the iPad is a real extended monitor, not a mirror of the desktop.
3. Keep palm rejection, finger scroll and pen drawing working together.

## What already exists

The iPad app and protocol are done. The Linux sender drops the pen data.

- iPad sends `pencil` when the sender advertises protocol `pv >= 3`:
  `iOS/OpenSidecarPhoneApp.swift:1211` (`routeTouches`), `Mac/InputInjector.swift:133`
  is the working macOS reference for pressure/tilt/hover/proximity.
- Palm rejection is already in the iPad app: resting fingers are ignored while the pen is down
  (`iOS/OpenSidecarPhoneApp.swift` `routeTouches`, `!inputEngine.hasActivePen`).
- Protocol struct: `Pencil { phase, x, y, pressure, azimuth, altitude, rotation, t }`
  at `linux/crates/opendisplay-proto/src/control.rs:354`; `PencilPhase` at 345.
- Sender advertises `pv: 3` (`linux/crates/opendisplay-session/src/sender.rs:307`), so the iPad
  already uses the pencil wire path.
- Incoming action is routed at `linux/crates/od-sender/src/session.rs:1286`
  (`SenderAction::Pencil`), then calls `InputSink::pencil`.
- That trait method is a no-op: `linux/crates/od-sender/src/backend/mod.rs:429`
  ("Pencil events are not mapped to the pointer yet; dropped").
- `SenderAction::Proximity` is also ignored at `linux/crates/od-sender/src/session.rs:1291`.

## Pencil implementation plan

Add a uinput virtual pen device (do not try to use `zwlr_virtual_pointer_v1` for pressure;
it has no pressure/tilt).

Suggested shape:

- New module, e.g. `linux/crates/od-sender/src/pen.rs`, owning a uinput device:
  - `ABS_X`, `ABS_Y` (0..65535)
  - `ABS_PRESSURE` (0..65535)
  - `ABS_TILT_X`, `ABS_TILT_Y` (-90..90, or the range libinput expects)
  - `ABS_DISTANCE` for hover if useful
  - `BTN_TOOL_PEN`, `BTN_TOUCH`, `BTN_STYLUS`, `BTN_STYLUS2`
  - `INPUT_PROP_DIRECT` so the compositor treats it like a screen tablet
  - Device name: `OpenDisplay Pen`
- Map `pencil.x/y` (normalised to the streamed output) to the tablet range.
  Niri 26.04 supports `input { tablet { map-to-output "..." } }`,
  `map-to-focused-output`, and `map-to-focused-window`; the virtual pen can be pinned to the
  virtual/dummy output. Do not hardcode a desktop layout if the compositor can map the device.
- Phases:
  - `hover`: tool in range, `BTN_TOUCH` up, pressure 0
  - `down`: `BTN_TOUCH` down, pressure
  - `move`: pressure, tilt
  - `up`: `BTN_TOUCH` up, pressure 0
  - `Proximity`: enter/leave range
- Tilt: port `deriveTilt(azimuth:altitude:)` from `Mac/InputInjector.swift`
  (Apple Pencil sends azimuth and altitude; convert to tilt X/Y).
- Add `/dev/uinput` access to the installer: udev rule or documented group/permission.
  Current host: `/dev/uinput` is `crw-rw----+ root:input`.
- Implement `InputSink::pencil` and `proximity` for the Wayland injector
  (`linux/crates/od-sender/src/wayland/input.rs:153`). X11 is optional but the same pen
  module can be used with the existing `Mapper` rect (`backend/x11/input.rs`).
- Tests: phase mapping, tilt conversion, normalised coordinate mapping; a fake uinput sink
  for unit tests if the real device is not available in CI.

No iPad app rebuild and no protocol change should be needed. If a capability handshake is
missing, the sender already advertises pv 3; verify the iPad's `macSupportsPencilWire`
logic in `Shared/StreamReceiver.swift:81` (`macProtocolVersion >= 3`).

## niri virtual output

Niri 26.04 has no virtual outputs. PR #3800 adds them and is **open, not merged**:
https://github.com/niri-wm/niri/pull/3800 (1,919 additions, 21 files, updated 2026-12-06).

A merged/buildable copy is at `/home/jay/projects/niri-virtual`:
- `git pull --no-rebase origin pull/3800/head` (plain `git pull` fails on divergent branches)
- `TMPDIR=/home/jay/projects/niri-virtual/.build-tmp cargo build --release`
- binary: `/home/jay/projects/niri-virtual/target/release/niri`
- build: 58s incremental, 140 MB binary.

Verified in a headless niri session:

```bash
niri msg create-virtual-output --name testipad --width 1920 --height 1200 --refresh-rate 60
niri msg outputs   # shows testipad at 1920x1200
niri msg remove-virtual-output testipad
```

OpenDisplay today supports niri only as "existing outputs only": it can capture and inject
input but cannot create a display (`od-sender doctor` says so). Add a niri backend that:
1. Calls the niri IPC `create-virtual-output` with the receiver's `hello` width/height/refresh.
2. Waits for the output to appear and configures position/scale if needed.
3. Streams it as the selected output (the existing adopt/existing-output path).
4. Removes it on exit, including crash cleanup.

This depends on the patched niri being the running compositor. The PR is not in niri 26.04.
Without it, a dummy HDMI/DP plug is the zero-code workaround.

## Build / test environment

- Arch Linux, niri 26.04, i5-13600KF (14C/20T), RTX 3060 Ti.
- `/tmp` is a small tmpfs with a quota: always build with
  `TMPDIR=/home/jay/projects/opendisplay/.build-tmp` (or similar on `/home`).
- OpenDisplay release build: 1m06s cold, ~34s incremental (od-sender), target ~683 MB.
- Do not kill or replace the running niri from inside the session; test the compositor in a
  separate TTY/headless runtime and clean up the patched niri process by PID (never
  `pkill -f niri`, it can match the shell).

## Order of work

1. Pencil uinput module + Wayland `InputSink::pencil` + tests.
2. Installer/udev permission and docs.
3. Test on the host with a running patched niri + OpenDisplay, or with a dummy output.
4. niri backend for virtual output creation/removal after the PR lands or when running the
   patched build.
5. Only then consider pinch-to-zoom; the current `Touch` protocol is single-point and would
   need a protocol + iPad app change.
