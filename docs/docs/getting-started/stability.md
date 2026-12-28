---
sidebar_position: 2
---

# Versions and stability

ShojiWM follows [Semantic Versioning](https://semver.org/) from 1.0.0 on. Your
config is a program written against ShojiWM's API, so the version number is
about that: a config that works on 1.0 keeps working on every later 1.x.

## What is stable

| Part | What a 1.x release keeps |
| --- | --- |
| TypeScript config API | Everything exported from `shoji_wm`, `shoji_wm/types` and `shoji_wm/ipc`, and what it does |
| IPC | The protocol of `createIpcServer()`, and the methods and events the default config offers (see [Default config](../configuration/default-config.md)) |
| Command line | The options in `shoji_wm --help`, and their environment variables |

New functions, props, options and IPC fields can appear in a minor release
(1.1, 1.2, ...). Ignore the IPC fields you do not know.

If something has to go, it is marked `@deprecated` first, which your editor
shows, and removed in 2.0 at the earliest.

## What is not

These can change in any release. The [changelog](https://github.com/bea4dev/ShojiWM/blob/main/CHANGELOG.md)
says when they do.

- **The Rust API**: `shojiwm_lib` and `shojiwm_rs`, so also Rust configs and
  runtimes for other languages.
- **Anything marked "Experimental"** in its documentation, such as HDR output.
- **How the default config looks and feels**: colors, sizes, animations and key
  bindings. Your own copy in `~/.config/shojiwm` never changes by itself.
- **`@internal` items**, log messages, and `SHOJI_*_DEBUG` variables.

A fix can change behavior that was plainly a bug. If a 1.x update breaks your
config in any other way, that is a bug too: please
[report it](https://github.com/bea4dev/ShojiWM/issues).
