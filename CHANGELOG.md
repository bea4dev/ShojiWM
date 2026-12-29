# Changelog

What a version number promises is described in
[Versions and stability](https://bea4dev.github.io/ShojiWM/docs/getting-started/stability).

## 1.0.0 (2026-12-29)

The first stable release. The TypeScript config API, the IPC and the command
line stay compatible for all of 1.x.

The list covers the main changes since `0.0.1-alpha`.

### Added

- Default config: a Material 3 Expressive design, a window overview, a window
  switcher (grid or 3D), and drag and drop feedback. A frame in the overview
  shows what will be on the screen after a click, and a preview shows where a
  dragged window snaps. It goes with
  [shoji-bar-4](https://github.com/bea4dev/shoji-bar-4), whose display settings
  go over the output settings of the config.
- Default config, tiling: `Super` + `H` shows two windows side by side, half of
  the screen each. `Super` + `Ctrl` + `←` / `→` (with `Shift`: along with the
  window) goes on to the monitor beside at the end of the row.
- The default config is created on the first start, or with
  `shoji_wm --init-config`.
- Config languages: Rust configs with `shojiwm_rs`, and a runtime interface for
  other languages.
- Composition: output compositions with 3D scenes, output overlays, session lock
  scenes, popups, and box shadows.
- Outputs: variable refresh rate, gamma control, headless outputs, GPU selection
  and multi-GPU support, and HDR (experimental).
- Input: keyboard layout and lock key state, key code bindings, laptop lid
  switch, touchpad pinches, pointer confinement, and custom pointer
  acceleration curves (`accelProfile: "custom"`).
- Screen sharing: a screenshot portal, single-window capture, an external source
  picker, and a frame rate limit (`COMPOSITOR.portal.screencast.maxFps`).
- Protocols: explicit sync, ext-data-control, xdg-toplevel-drag,
  xdg-toplevel-tag, content type, alpha modifier, virtual keyboard and pointer,
  keyboard shortcuts inhibit, and the KDE Plasma protocols plasmashell needs. A
  key binding with `inhibited: true` still fires while a client inhibits
  shortcuts.
- `COMPOSITOR.quit()` and `COMPOSITOR.reload()`. `COMPOSITOR.key.builtin` turns off
  the built-in `Super` + `Shift` + `Q` (quit) and `Super` + `Shift` + `R` (reload).
- A NixOS module and flake.

### Changed

- Blur, 3D scenes and screen capture skip work that cannot be seen. The
  `optimize` settings take `"auto"`, `true` or `false`.
- A change in a bar or panel with blur behind it redraws only that part of the
  screen, not all of the bar or panel and everything below it. Effects that read
  the layer in other ways can have that too, with `optimize: { partialRedraw: true }`.
- The compositor asks for a higher CPU priority where the system allows it.
- 8-bit outputs prefer a format that lets Intel GPUs compress the framebuffer,
  which saves power ([#257]).

### Fixed

- Closing a window on the same frame as an output or input device change could
  restart the config runtime, losing its state ([#188]).
- Default config: GTK 4 applications remember the size of a floating window
  ([#193]), and a window no longer opens a pixel smaller or larger than it
  asked at output scales other than 2.
- An output that mirrors another also shows its bars, panels and lock screen.
  Clients no longer see it as an output of its own.
- A deadlock when a popup lets go of its grab ([#252]).
- With an NVIDIA GPU, effects no longer keep the CPU spinning ([#253]).
- A window opens at the scale of the screen it opens on ([#254]).
- A window left behind on another workspace no longer keeps the keyboard when the
  new one is empty ([#256]).
- A monitor that fails to come back after a reset is tried again ([#258]).
- `scrollMethod: "none"` also applies to touchpads ([#260]).

[#188]: https://github.com/bea4dev/ShojiWM/issues/188
[#193]: https://github.com/bea4dev/ShojiWM/issues/193
[#252]: https://github.com/bea4dev/ShojiWM/pull/252
[#253]: https://github.com/bea4dev/ShojiWM/pull/253
[#254]: https://github.com/bea4dev/ShojiWM/pull/254
[#256]: https://github.com/bea4dev/ShojiWM/pull/256
[#257]: https://github.com/bea4dev/ShojiWM/pull/257
[#258]: https://github.com/bea4dev/ShojiWM/pull/258
[#260]: https://github.com/bea4dev/ShojiWM/pull/260
