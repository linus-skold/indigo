# indigo

indigo gives each monitor its own set of virtual workspaces on Windows 11. The workspaces are dynamic: a monitor starts with one, and you make more when you need them.
A switch on one monitor does not change the other monitors.

## Features

- Each monitor has its own workspaces. A switch on one monitor does not change the other monitors.
- Workspaces are dynamic. You make them and remove them as you need.
- A slide animation shows each switch. You can turn it off.
- Hotkeys switch workspaces and move windows. See "Hotkeys".
- A tray icon shows the active workspace of each monitor.
- indigo shows all hidden windows when it exits or crashes. See "Safety".

## Requirements

- Windows 10 or Windows 11. The default hide method (cloak) was tested on Windows 11 build 26300 only. On other builds, indigo can use the fallback.
- The Rust toolchain (`cargo`). Get it from https://rustup.rs.

## Install

Run this command:

```
cargo install --git https://github.com/linus-skold/indigo
```

Cargo puts `indigo.exe` in `~/.cargo/bin`. This folder is normally on your `PATH`.

## Run and quit

- Run `indigo.exe`. It has no window. It shows a tray icon.
- To quit, right-click the tray icon and select "Exit". indigo shows all hidden windows.

## Environment variables

| Variable | Effect |
|---|---|
| `INDIGO_NO_CLOAK` | Set it to use the hide fallback and not the cloak. |
| `INDIGO_NO_ANIM` | Set it to turn the slide animation off. |

## How it works

Windows virtual desktops are global. They affect all monitors. indigo does not use them.
indigo emulates workspaces:

- indigo tracks the top-level windows of each monitor.
- When you switch a workspace, indigo hides the windows of the old workspace on that monitor.
- Then indigo shows the windows of the new workspace.
- indigo hides a window with one of two methods. See "Hide methods".
- New windows go to the active workspace of the monitor where they appear.
- If you drag a window to another monitor, it joins the active workspace of that monitor.

## Taskbar buttons

- A window that indigo hides loses its taskbar button, so the taskbar shows only the windows of the active workspaces. indigo uses the documented `ITaskbarList::DeleteTab` for this, and `AddTab` when the window is shown again.
- `hidden.json` records for each window if the button was removed (`tab_removed`; an old file without the field counts as false). Every restore path adds the button again: exit, panic hook, `WM_ENDSESSION`, crash recovery, a give-up, and the retry of a pending window. The exit paths use their own `ITaskbarList` object, not the one of the main thread.
- If the shell restarts (`TaskbarCreated`), the taskbar forgets its buttons. indigo then removes the buttons of the windows that are still hidden again.
- Because the button is gone, you cannot switch to a hidden window with a click on the taskbar any more. The Alt+Tab path stays as it was. Whether a cloaked window shows in Alt+Tab is not tested (see the limitations).

## Dynamic workspaces

- Each monitor always has one empty workspace at the right end (an "N+1" workspace, as in GNOME). A monitor with no windows has only this one workspace. A monitor with windows has the workspace with the windows and the empty one. A new monitor (display change) also gets one.
- When a window comes to the empty workspace at the end (a new window, a move, or a window from another monitor), indigo adds a new empty workspace after it.
- Ctrl+Alt+Shift+Right moves the foreground window to the next workspace. From the last workspace with windows, the window goes to the empty workspace at the end. Ctrl+Alt+Shift+Left does the same to the left: on the first workspace, it makes a new first workspace, and the numbers of the others go up by one.
- A window that is alone on its workspace does not move to the empty workspace at the end, or to the left of the first workspace. This would only swap the two workspaces.
- The view follows the window. The slide runs in the direction of the move.
- An empty workspace in the middle that is not active is removed at once (when you leave it, or after a move, or when its last window closes). The numbers close the gap. The workspace at the end stays when you leave it. If the last workspace with windows becomes empty and is not active, indigo removes it, so that only one empty workspace stays at the end. If the active workspace is empty and next to the empty workspace at the end, they are one workspace.
- Ctrl+Alt+Left and Ctrl+Alt+Right switch between existing workspaces. They do not wrap. Ctrl+Alt+Right from the last workspace with windows goes to the empty workspace at the end. At the first workspace and at the empty workspace at the end, nothing happens (no bounce).
- The number keys work for workspaces that exist. A number beyond the count does nothing.
- The tray menu and the number box show "N / count". The count includes the empty workspace at the end, for example "3 / 3" when you are on it.

## Workspace overview

Ctrl+Alt+Up opens an overview of the workspaces of the monitor that has the cursor. Ctrl+Alt+Up again, Ctrl+Alt+Down or Esc closes it.

- The overview is a topmost, dimmed window over the work area of that monitor. It is a tool window: it is not on the taskbar and not in Alt+Tab. It is excluded from capture (`WDA_EXCLUDEFROMCAPTURE`), so the snapshots of the slide never show it.
- There is one card for each workspace, in order. The empty workspace at the end has a card with "+  New workspace". A click on it switches there. A card shows the number (a dot marks the active workspace), a picture of the workspace, and the icon and title of each window. A card shows at most 4 rows. If there are more windows, the last row says "+N more".
- The picture is the cached snapshot of the slide animation. The active workspace shows the live desktop. If there is no snapshot, or if `INDIGO_NO_ANIM` is set, the card shows a plain placeholder.
- Mouse: a click on a card switches to that workspace. A click on a window row switches to its workspace and focuses that window. A click outside the cards closes the overview.
- Keyboard: the arrow keys mark a card (no wrap), Enter switches, 1..9 switch to that card, Esc closes.
- The overview takes the foreground while it is open. If it closes without a switch, the window that had the focus before gets it back (if it still exists). If you go to another window, the overview closes and does not take the focus back.
- A switch from the overview uses the same code as Ctrl+Alt+Left / Right: the model, the hide and show actions, the slide, and the focus rule. `hidden.json` is written before the actions, as for every switch.
- Any other indigo hotkey closes the overview first. A display change also closes it.

## Hide methods

| Method | How | Effect |
|---|---|---|
| Cloak (default) | The shell COM interface `IApplicationView::SetCloak` | Instant. No hide or show animation. The taskbar button is removed separately (see "Taskbar buttons"). |
| Hide (fallback) | `SetWindowPos(SWP_HIDEWINDOW)` | The DWM plays a hide and show animation. The taskbar button goes away by itself. |

- At start, indigo connects to the shell (`CLSID_ImmersiveShell`, `IApplicationViewCollection`, `IApplicationView`). If this works, indigo cloaks. If not, indigo hides.
- If a cloak call fails for one window, indigo hides that window with the fallback. After 3 failures in a row, indigo uses the fallback for all windows.
- indigo records the method of each hidden window in `hidden.json`. Exit and crash recovery undo the same method. A file without a method field means "hide".
- Set the environment variable `INDIGO_NO_CLOAK` to force the fallback.
- If you pick a hidden window with Alt+Tab (if it shows there), indigo switches the monitor of that window to its workspace. indigo does this only if the user gave input in the last 500 ms, and at most once for each monitor in one second. If an app activates its own hidden window, indigo does not switch. It moves the focus to a visible window or to the desktop.
- indigo checks the real state (`DWMWA_CLOAKED`) after each uncloak. If a window stays cloaked, or if it is on another native virtual desktop (`IVirtualDesktopManager`), it becomes "pending". It stays in `hidden.json`, and indigo tries again every second and when the shell restarts. At exit, a window that stays cloaked stays in `hidden.json`, and the next start tries again.
- The exit, panic and `WM_ENDSESSION` paths make their own connection to the shell. They do not use the connection of the main thread.
- A cloak call goes to the shell, not to the app. A hung app does not block it. `indigo.exe --selftest` shows this: a window of a hung thread cloaks in about 3 ms.
- Risk: the cloak interface is undocumented. The vtable slots and the IIDs can change in a Windows update. indigo was tested on Windows 11 build 26300 (IApplicationView `372E1D3B-38D3-42E4-A15B-8AB2B178F513`, IApplicationViewCollection `1841C6D7-4F9D-42C0-AF41-8747538F10E5`, SetCloak at vtable slot 12). If a Windows update breaks it, indigo uses the fallback. Run `indigo.exe --selftest` to check the cloak on a window that indigo creates. It exits with code 0 if the test passes.
- A cloaked window uses the same shell flag as a window on another native virtual desktop. If the shell uncloaks a window (for example when you switch the native desktop), indigo sees EVENT_OBJECT_UNCLOAKED and cloaks the window again. This is not tested on a real desktop switch.

## Slide animation

A workspace switch slides the old and the new content across the work area of that monitor (the taskbar stays). A higher workspace number moves the content left. The other monitors do not change.

How it works:

1. indigo keeps a desktop capture (DXGI desktop duplication) for each monitor. The overlay window is excluded from the capture (`WDA_EXCLUDEFROMCAPTURE`).
2. On a switch, indigo puts a topmost, click-through, non-activating overlay on the monitor. It shows the picture of the old workspace. Only after the overlay is on screen, indigo cloaks and uncloaks the real windows underneath.
3. The slide starts when the real switch is done. A critically damped spring moves the two pictures (about 350 ms). A thread for each monitor draws the frames with a vsync-paced `Present`, so a busy main thread does not make it stutter. Mixed refresh rates work because each monitor has its own thread.
4. The incoming picture is the snapshot of that workspace from the last time that you left it. If there is none, it is a dark background. About 50 ms after the real switch, indigo swaps in the live picture under the moving layer.
5. A new switch on the same monitor during a slide starts from the current picture and keeps its speed. Other monitors animate on their own.
6. The overlay is removed when the slide ends and the live picture is in place.

The constants (curve, timing, limits) are in `src/anim/spring.rs`.

Safety:

- All overlay windows belong to one small thread that only handles messages. The render threads draw into the swap chains but own no window. A hide request from the main thread, the exit paths or the backstop timer is therefore handled even if a render thread hangs. A hide request acts only on windows of class `indigo_anim_overlay` of this process.
- A watchdog removes the overlay at most 1.5 s after the start. The main thread has a second timer (1.6 s). It starts at every switch, also when the animation gave up. Tray Exit, `WM_ENDSESSION`, a panic, a fatal error and a display change remove all overlays first.
- If the capture or the GPU fails, indigo logs it once and uses the instant cloak switch.
- Set the environment variable `INDIGO_NO_ANIM` to turn the animation off. The old workspace number box appears then.
- There is no number box during a slide.

What appears on screen when the animation runs: a picture of your work area covers the monitor for about 0.4 to 0.6 s, and it slides sideways. The mouse is not blocked: clicks go to the windows under the overlay.

Self-tests:

- `indigo.exe --selftest` shows no overlay and no animation. It tests the cloak on windows that indigo creates.
- `indigo.exe --selftest-visual` tests the animation. It shows overlays on the primary monitor for about 2 s in total (a dark blue test color, one slide, and one frozen overlay for the watchdog). It prints the frame times. Run it only when you agree.

## Hotkeys

| Hotkey | Action |
|---|---|
| Win+Ctrl+Alt+1..9 | Switch to workspace N on the current monitor (if it exists) |
| Win+Ctrl+Alt+Shift+1..9 | Move the foreground window to workspace N (if it exists) |
| Ctrl+Alt+Left / Right | Previous / next existing workspace (no wrap) |
| Ctrl+Alt+Shift+Left / Right | Move the foreground window to the previous / next workspace (the empty one at the end for the last), and follow it |
| Ctrl+Alt+Up | Open the workspace overview on the monitor that has the cursor (a second press closes it) |
| Ctrl+Alt+Down | Close the workspace overview |

Keys inside the overview: Left / Right / Up / Down mark a card, Enter switches, 1..9 switch to that card, Esc closes.

The current monitor is the monitor of the foreground window.
The overview uses the monitor that has the cursor.
If there is no usable foreground window, it is the monitor under the cursor.
The hotkeys are constants at the top of `src/win.rs`.
If indigo cannot register a hotkey, it writes a line to the log and continues.

## Tray icon

The tray menu shows each monitor and its active workspace. Use "Exit" to stop indigo.

## Safety

- On exit, indigo shows all windows that it hid. This includes tray Exit, `WM_ENDSESSION`, Ctrl+C or console close, and a panic.
- indigo writes the hidden windows (HWND and PID) to `%LOCALAPPDATA%\indigo\hidden.json` before it hides a window.
- After a crash, the next start of indigo shows the windows that are still valid.
- The old name of indigo was "indi". At start, indigo moves the entries of `%LOCALAPPDATA%\indi\hidden.json` into the new `hidden.json`, and then removes the old file.
- Only one instance runs. The log is `%LOCALAPPDATA%\indigo\indigo.log`.
- If a monitor is removed, indigo shows the hidden windows of that monitor.

## A hung explorer

The cloak calls, `DeleteTab`, `AddTab` and the desktop check are COM calls to explorer. A hung explorer can block such a call without a time limit (this is not tested, it follows from how COM works). indigo protects itself:

- In normal operation, all these calls run on one separate thread. The main thread waits at most 0.4 s for a cloak, uncloak or desktop answer. After a timeout, the shell counts as busy for 5 s, and calls fail at once. A failed hide falls back to `SWP_HIDEWINDOW`. A failed uncloak makes the window pending. The taskbar button calls are only queued: nobody waits for them.
- The exit paths (tray Exit, `WM_ENDSESSION`, panic, console handler) and the crash recovery first show every window with `SWP_SHOWWINDOW`, with no COM. Then a helper thread does the uncloak and the `AddTab` with its own objects, and the exit path waits at most 2 s for it. An entry that failed or did not finish in time stays in `hidden.json`. A COM object is made only if an entry needs it.
- A cloak call that has started cannot be stopped. If its caller gave up (timeout) and the window was hidden with SWP instead, the late cloak can still land. The shell thread keeps a list of such calls: a show of that window is never complete (the window stays pending, with its record in `hidden.json`), and the main thread gets a message when the call ends. It then keeps the window hidden (the record already restores a window that is cloaked and hidden), or makes it pending so that the retry uncloaks it. The exit paths treat these windows, and windows with a started taskbar call, as unfinished and keep them in `hidden.json`. The exit path also closes the queue of the shell thread first, so that no late `DeleteTab` follows the `AddTab`.
- While the shell is busy (5 s after a timeout), the calls fail at once as "busy". This does not count as a failure of the cloak backend.
- If a cloak call fails and indigo hides the window with SWP instead, it first writes method Hide into the record (mirror and `hidden.json`), and only then hides the window. A panic or a kill in between still leaves a record that makes the restore show the window. I did not add a second rule that would show a not-cloaked, not-visible window with method Cloak: a restore cannot tell such a window from one that closed to the tray, so the rule would show windows that must stay hidden.
- AddTab calls that the shell thread has queued and not run when the exit starts are run by the exit helper thread. If they fail, the window stays in `hidden.json` with `tab_removed`. The late-call message carries the process id of the window, so a reused handle is ignored.
- Only a window that was hidden with SWP gets an SWP show on restore. A window with the method cloak is only uncloaked, so a restore that runs twice does not show a window that closed to the tray.
- Only the main thread writes the list of hidden windows in normal operation (the shell thread sends a message). One lock protects every write of `hidden.json`.
- A pending window is tried again with a back-off per window (1 s, 2 s, 4 s ... 60 s; back to 1 s after a success or when the shell works again). The first failure is logged, then at most one line a minute for each window. `hidden.json` is written only when the list changes. A shell restart resets the back-off.

## Build and test

```
cargo build --release
cargo test
target\release\indigo.exe --selftest
```

`--selftest-visual` is a separate test that shows overlays for about 2 s.

The binary is `target\release\indigo.exe`.

## Fullscreen windows and the focus

- indigo changes the foreground window only after a switch or a move that you start (hotkey, or a taskbar or Alt+Tab activation that indigo follows). Retry, verify, late calls, display changes and new windows never change the focus.
- After a switch on monitor A, indigo focuses a window on A only if the foreground window is on A, is hidden by indigo, or is the desktop. A window on another monitor keeps the focus. A window that covers its whole monitor (fullscreen, also borderless) on A keeps the focus too, unless indigo hid it.
- The desktop gets the focus only as the last resort, when the focus was on a window that indigo just hid on that monitor and no visible window of the active workspace is left. The desktop is not fullscreen, so the taskbar can show then.
- indigo does not use `ITaskbarList2::MarkFullscreenWindow` on windows of other apps. This could be a later step if the taskbar still shows over a fullscreen window.
- A fullscreen window without a title is not tracked (indigo tracks only windows with a title). It stays visible on all workspaces of its monitor.

## Known limitations

- Animation: the incoming picture can be old for a moment (the snapshot of the last visit, or a dark background if there is none). The live picture replaces it after the switch.
- Animation: the snapshot of a workspace is dropped when a window opens, closes or moves to or from it, and on "move window". Changes of the content inside a window that you do not see are not tracked.
- Animation: input is not blocked. Clicks and keys go to the windows under the overlay during the slide.
- Animation: protected content (some video) can look black in a snapshot. Rotated monitors do not animate. The capture is lost on the secure desktop (UAC), and indigo then uses the instant switch.
- Animation: there is no trackpad gesture yet. The slide runs from a hotkey only.
- Taskbar buttons: `ITaskbarList` cannot tell if a button is there. The result of `DeleteTab` and `AddTab` is only checked by the return value (the self-test does this on a window that indigo creates). The visual result is not tested. The buttons of windows that other programs hide or show can differ from indigo's record.
- Alt+Tab: it is not known (not tested) if a window that indigo cloaked shows in Alt+Tab. indigo does not change the Alt+Tab behavior.
- Animation: the first stall of the compositor right after a switch can still delay the start of the slide. indigo waits for the stall to end before the slide starts. This is not yet measured on all systems.

- Some Intel graphics drivers use Ctrl+Alt+arrows for screen rotation. Then indigo cannot register the prev/next hotkeys. indigo logs this and continues. Other apps can also use Ctrl+Alt+Shift+arrows. If the registration fails, indigo logs it and continues.
- The workspace numbers can change when a workspace is removed or added in front. The state of the workspaces is not saved.
- The first slide into a new workspace shows a dark background for a moment, because there is no snapshot of it.
- A non-elevated indigo cannot hide elevated windows. indigo logs a warning. After 3 tries in 5 seconds, indigo stops to hide that window and leaves it visible.
- After a switch to an empty workspace, indigo moves the focus to the desktop, because a cloaked window can keep the keyboard focus.
- Some apps show themselves again. indigo hides them again (up to 3 tries in 5 seconds), but a window can flicker.
- indigo skips windows that other programs cloaked, for example on other native virtual desktops. It does not skip windows that indigo cloaked.
- Windows on a removed monitor go to the monitor where Windows puts them, on the active workspace.
- Workspace state is not saved. After a restart, all windows are on workspace 1.
- There is no tiling and no config file. Change the hotkeys in the source.
