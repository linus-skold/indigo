# Design: smooth swipe animation (step 2)

Status: built. This file describes what the code does (`src/anim/`). The code is new and the
visual result was not yet reviewed by the user.

## Goal

A workspace switch on one monitor slides the old content out and the new content in, like
macOS Spaces. The other monitors do not change. The instant cloak switch (step 1) stays the
base. The animation is a cover on top of it.

## What the code does

1. Warm-up. At start and after a display change, each monitor gets a worker thread that makes
   a D3D11 device, a DXGI desktop duplication (the capture), and a hidden overlay window with a
   flip-model swap chain. The overlay has `WDA_EXCLUDEFROMCAPTURE`, so the capture never sees it.
2. Cover. On a switch, the main thread calls `Animator::begin`. The worker reads the newest desktop
   picture (work area only), keeps it as the snapshot of the old workspace, copies the snapshot of
   the target workspace (or a dark background) into the second layer, presents the first frame
   with the old picture, shows the overlay and waits for `DwmFlush`. It then answers. The main
   thread waits at most 150 ms. If there is no answer, it does the instant switch.
3. Switch. Only after the answer, the main thread cloaks and uncloaks the real windows. It
   shows the new windows first and hides the old ones after that. It then calls `switch_done`.
4. Slide. The worker waits for `switch_done`. It presents the static first frame until a present
   is fast again (it absorbs a compositor stall), and then starts the clock. The two layers move
   with a critically damped spring (`src/anim/spring.rs`). A higher workspace number moves the
   content left. Each frame is a few `CopySubresourceRegion` calls, with no shader. The frames come
   from a vsync-paced `Present(1)` with a frame latency of 1.
5. Live picture. 50 ms after `switch_done`, the worker reads the capture again. If there is a new
   picture, it replaces the incoming layer under the moving content. This picture also becomes the
   snapshot of the new workspace.
6. End. When the spring has settled and the live picture is in, the overlay is hidden. A watchdog
   hides it 1.5 s after the start in any case. The overlay windows belong to a separate owner thread (it only pumps messages), so a hide request works also if a render thread hangs.

## Retarget

A new `begin` during a slide does not make a new overlay. The worker draws the current composite
into the old layer, and starts a new spring from progress 0. The speed in pixels per second is
kept (`retarget_velocity`; a reverse changes the sign). No second animation is queued.

## Snapshot cache

`SnapCache` keeps 4 snapshots for each monitor, with the key (workspace, width, height). A new size
never uses an old picture. The least recently used snapshot leaves first. A "move window" drops
the snapshots of the two workspaces. A display change drops all.

## Concerns and what the code does

| Topic | Behavior |
|---|---|
| Latency | The cover takes about 1 frame (`DwmFlush`). The slide starts after the real switch. |
| Stale pictures | The incoming layer is the last snapshot, or a dark background. The live picture replaces it. |
| Slow apps | A window that repaints late appears after the live swap, under the overlay or after it. |
| Input | The overlay is click-through. Input is not blocked. |
| Hotkey in a slide | The slide retargets (see above). |
| Multi-monitor and DPI | One worker for each monitor. All sizes are physical pixels (per-monitor DPI v2). Only the work area slides, so the taskbar stays. |
| Mixed refresh rates | Each monitor has its own thread and its own vsync. The position comes from the clock. |
| Protected content | It can be black in a snapshot. |
| Failure | If a step fails or the answer is late, the instant switch runs and indigo logs it once. |
| Safety | `destroy_all` hides every overlay. It is called first in `restore_all_hidden` (tray Exit, `WM_ENDSESSION`, panic hook, fatal error, console handler). A display change resets all workers. A main thread timer (1.6 s, armed at every switch) hides the overlays if a worker hangs (the owner thread handles the request). After a lost capture (lock screen, UAC) the worker builds a new Gfx on the next switch. A panic of an animation thread only turns the animation off. The cloak logic and `hidden.json` did not change. |
| Off switch | The environment variable `INDIGO_NO_ANIM`. |

## Flash analysis (not verified on screen)

The cause of the flash in the first cloak build was not observed by the agent. The likely causes:

- The old windows were hidden before the new windows were shown. Each cloak call takes about
  2.5 ms, so with many windows the desktop shows for some frames. The model now returns the shows
  before the hides.
- The "N / 9" box appeared and faded at the same time.
- Windows that are uncloaked paint again, and the focus changes at the same time.

With the animation, the overlay covers all of this. Without it (`INDIGO_NO_ANIM`), only the first
change is fixed.

## Module layout

```
src/anim/mod.rs        Animator (main thread side), worker thread, the slide state machine, visual self-test
src/anim/gfx.rs        D3D11, desktop duplication, overlay window, swap chain, overlay registry
src/anim/spring.rs     constants, spring, retarget, direction, layer clipping, frame statistics (pure)
src/anim/snapcache.rs  snapshot cache (pure)
```

## Not done

- A trackpad gesture (an interactive swipe).
- Dots or a number during the slide. The old box is off during a slide.
- Snapshot refresh for workspaces that change when they are not visible.
