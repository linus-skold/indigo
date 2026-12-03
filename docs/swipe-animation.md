# Design: smooth swipe animation (step 2)

Status: design only. Nothing in this file is built.

## Goal

A workspace switch on one monitor slides the old content out and the new content in.
The slide takes about 200 ms. The other monitors do not change.
The instant cloak switch (step 1) stays the base. The animation is a cover on top of it.

## Approach

1. Create a full-monitor overlay window on the target monitor.
   It is topmost, click-through, layered or composed with DirectComposition.
   Set `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)` on it. The capture then never contains the overlay.
2. Capture the old workspace with Windows.Graphics.Capture (monitor capture, `GraphicsCaptureItem` for the `HMONITOR`).
   Keep the last frame as a texture. Better: keep a capture session running while the app is idle, so the latest frame is already in memory.
3. Show the overlay with the old frame. It covers the monitor at once.
4. Do the instant cloak switch under the overlay.
5. Wait 1 to 3 frames. Capture the new workspace.
   Use a frame whose time stamp is after the switch.
6. Animate with DirectComposition. Slide the old texture out and the new texture in, about 200 ms, with an ease-out curve.
   The direction comes from the hotkey (previous = right, next = left). For a number jump, compare the old and new number.
7. Remove the overlay. Remove the textures.

## Concerns

| Topic | Notes and plan |
|---|---|
| Latency | The capture of the new frame adds 1 to 3 frames (16 to 50 ms at 60 Hz). Start the animation only after the new frame arrives. Set a time limit of about 100 ms. |
| Stale or blank frames | A slow app can show a blank or old frame after the cloak change. Compare the frame time stamp to the switch time. If the frame is old, wait one more frame. At the time limit, use the last frame and accept a small artifact. |
| Input | Windows under the overlay must not get input during the animation. Make the overlay not click-through for the 200 ms, or ignore hotkeys until the end. Release input at once at the end. |
| Hotkey during animation | Finish the running animation at once (jump to the end), then start the next switch. |
| Multi-monitor | One overlay per animated monitor. A capture item per monitor. Other monitors are not touched. |
| DPI | The process is per-monitor DPI aware v2. The overlay size is the monitor size in physical pixels. Textures use physical pixels. Mixed DPI needs no scale step. |
| Protected content | DRM video can show black in a capture. The result is a black slide for that window. Accept, or skip the animation if a protected window is visible. |
| HDR and color | Capture format `B8G8R8A8`. HDR monitors can change colors. Use the scRGB format only if a test shows a color shift. |
| GPU load | A full-screen texture at 4K is about 32 MB. Create the textures on demand and free them after the animation. |
| Failure | If any step fails (no capture support, device lost, time limit), do the instant switch with no animation. Log it once. The user must never wait or lose a window. |
| Safety | The overlay must never hold a window. It is a separate top-level window. On exit or panic it is destroyed with the process. The cloak logic and `hidden.json` do not change. |

## Suggested module layout

```
src/anim/mod.rs        public API: Animator::switch(monitor, direction, do_switch: FnOnce())
src/anim/capture.rs    Windows.Graphics.Capture session for one monitor, latest-frame cache
src/anim/overlay.rs    full-monitor window, display affinity, DirectComposition visual tree
src/anim/slide.rs      easing and timeline (pure, unit-testable)
```

`Animator::switch` calls `do_switch` (the model switch with cloaking) while the overlay shows the old frame.
It returns at once. The animation runs from a timer on the main thread, so no new thread owns window state.

## Suggested crates and features

- `windows`: add the features `Graphics_Capture`, `Graphics_DirectX`, `Graphics_DirectX_Direct3D11`,
  `Win32_Graphics_Direct3D11`, `Win32_Graphics_Direct3D`, `Win32_Graphics_Dxgi`, `Win32_Graphics_DirectComposition`,
  `Win32_System_WinRT_Graphics_Capture`, `Win32_System_WinRT_Direct3D11`.
- No other crate is needed. A crate such as `windows-capture` can replace `capture.rs`, but it adds a dependency.

## Test plan (when built)

- Unit tests for `slide.rs` (easing values, direction choice).
- A manual test with one and two monitors, with mixed DPI, with a slow app, and with a video window.
- A test of the failure path: force an error in each step and check that the switch is still instant and correct.
