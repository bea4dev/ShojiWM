# Changelog

What a version number promises is described in
[Versions and stability](https://bea4dev.github.io/ShojiWM/docs/getting-started/stability).

## 1.0.0 (unreleased)

The first stable release. The TypeScript config API, the IPC and the command
line stay compatible for all of 1.x.

The list covers the main changes since `0.0.1-alpha`.

### Added

- Default config: a Material 3 Expressive design, a window overview, a window
  switcher (grid or 3D), and drag and drop feedback. It goes with
  [shoji-bar-4](https://github.com/bea4dev/shoji-bar-4), whose display settings
  go over the output settings of the config.
- The default config is created on the first start, or with
  `shoji_wm --init-config`.
- Config languages: Rust configs with `shojiwm_rs`, and a runtime interface for
  other languages.
- Composition: output compositions with 3D scenes, output overlays, session lock
  scenes, popups, and box shadows.
- Outputs: variable refresh rate, gamma control, headless outputs, GPU selection
  and multi-GPU support, and HDR (experimental).
- Input: keyboard layout and lock key state, key code bindings, laptop lid
  switch, touchpad pinches, and pointer confinement.
- Screen sharing: a screenshot portal, single-window capture, an external source
  picker, and a frame rate limit (`COMPOSITOR.portal.screencast.maxFps`).
- Protocols: explicit sync, ext-data-control, xdg-toplevel-drag,
  xdg-toplevel-tag, content type, alpha modifier, virtual keyboard and pointer,
  and the KDE Plasma protocols plasmashell needs.
- A NixOS module and flake.

### Changed

- Blur, 3D scenes and screen capture skip work that cannot be seen. The
  `optimize` settings take `"auto"`, `true` or `false`.
- The compositor asks for a higher CPU priority where the system allows it.

### Fixed

- Closing a window on the same frame as an output or input device change could
  restart the config runtime, losing its state ([#188]).
- Default config: GTK 4 applications remember the size of a floating window
  ([#193]), and a window no longer opens a pixel smaller or larger than it
  asked at output scales other than 2.
- An output that mirrors another also shows its bars, panels and lock screen.
  Clients no longer see it as an output of its own.

[#188]: https://github.com/bea4dev/ShojiWM/issues/188
[#193]: https://github.com/bea4dev/ShojiWM/issues/193
