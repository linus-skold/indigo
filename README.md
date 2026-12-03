# indi

indi gives each monitor its own set of 9 virtual workspaces on Windows 11.
A switch on one monitor does not change the other monitors.

## How it works

Windows virtual desktops are global. They affect all monitors. indi does not use them.
indi emulates workspaces:

- indi tracks the top-level windows of each monitor.
- When you switch a workspace, indi hides the windows of the old workspace on that monitor.
- Then indi shows the windows of the new workspace.
- indi hides a window with `SetWindowPos(SWP_HIDEWINDOW)`. This keeps the minimized and maximized state.
- New windows go to the active workspace of the monitor where they appear.
- If you drag a window to another monitor, it joins the active workspace of that monitor.

## Hotkeys

| Hotkey | Action |
|---|---|
| Win+Ctrl+Alt+1..9 | Switch to workspace N on the current monitor |
| Win+Ctrl+Alt+Shift+1..9 | Move the foreground window to workspace N |
| Ctrl+Alt+Left / Right | Previous / next workspace (wraps) |

The current monitor is the monitor of the foreground window.
If there is no usable foreground window, it is the monitor under the cursor.
The hotkeys are constants at the top of `src/win.rs`.
If indi cannot register a hotkey, it writes a line to the log and continues.

## Tray icon

The tray menu shows each monitor and its active workspace. Use "Exit" to stop indi.

## Safety

- On exit, indi shows all windows that it hid. This includes tray Exit, `WM_ENDSESSION`, Ctrl+C or console close, and a panic.
- indi writes the hidden windows (HWND and PID) to `%LOCALAPPDATA%\indi\hidden.json` before it hides a window.
- After a crash, the next start of indi shows the windows that are still valid.
- Only one instance runs. The log is `%LOCALAPPDATA%\indi\indi.log`.
- If a monitor is removed, indi shows the hidden windows of that monitor.

## Build and test

```
cargo build --release
cargo test
```

The binary is `target\release\indi.exe`.

## Known limitations

- Some Intel graphics drivers use Ctrl+Alt+arrows for screen rotation. Then indi cannot register the prev/next hotkeys. indi logs this and continues.
- A non-elevated indi cannot hide elevated windows. indi logs a warning. After 3 tries in 5 seconds, indi stops to hide that window and leaves it visible.
- A hidden window leaves the taskbar. You can reach it only when you switch back.
- Some apps show themselves again. indi hides them again (up to 3 tries in 5 seconds), but a window can flicker.
- indi skips windows that are cloaked, for example on other native virtual desktops.
- Windows on a removed monitor go to the monitor where Windows puts them, on the active workspace.
- Workspace state is not saved. After a restart, all windows are on workspace 1.
- There is no tiling and no config file. Change the hotkeys in the source.
