---
sidebar_position: 4.9
---

# Screen sharing

When an app asks to record the screen or a window, or to take a screenshot,
ShojiWM's xdg-desktop-portal backend asks which output or window to share. It
asks, in this order:

1. the config, through `COMPOSITOR.portal.onSourcePick`;
2. the `SHOJIWM_PORTAL_PICKER` program, if set (see
   [Installation](../getting-started/installation.md));
3. its own window.

Each one can leave the pick to the next.

## Answering from the config

```ts
COMPOSITOR.portal.onSourcePick((request, context) => {
  if (request.appId === 'com.obsproject.Studio') return 'DP-1';
  return undefined; // let the portal ask
});
```

The handler gets the request and returns, or resolves to, its answer:

| Answer | Meaning |
| --- | --- |
| an output name or window id from the request | share it |
| `null` | share nothing: the app's request is turned down |
| `undefined` | leave it to the portal's other pickers |

A handler that throws or rejects leaves the pick to the portal too, and so does
an answer that names something the request did not offer. There is one handler
at a time: a later `onSourcePick` replaces it, and the function it returns
removes it.

The request holds:

| Field | Meaning |
| --- | --- |
| `kind` | `"screencast"` or `"screenshot"` |
| `appId` | The asking app, `""` if unknown |
| `prefer` | `"window"` when the app asked for windows only, else `"screen"` |
| `outputs` | `{name, description, x, y, width, height, refreshMhz}` |
| `windows` | `{id, title, appId, toplevelIdentifier}`; `id` is ShojiWM's window id, as window snapshots carry it, and `toplevelIdentifier` is the window's `ext-foreign-toplevel-list-v1` identifier, for thumbnails through `ext-image-copy-capture-v1` |
| `toPickerJson()` | The request as a `SHOJIWM_PORTAL_PICKER` program reads it |

The handler may take its time, for example while the user chooses in a dialog.
If the app gives up first (it closes its session), `context.signal` is
cancelled: close the dialog then. An answer after that goes nowhere.

```ts
COMPOSITOR.portal.onSourcePick(async (request, context) => {
  const dialog = showMyDialog(request);
  context.signal.onAbort(() => dialog.close());
  return dialog.choice; // a Promise of an id, or null
});
```

## Asking another program

`COMPOSITOR.portal.runPicker(command, request, context)` asks a program written
for `SHOJIWM_PORTAL_PICKER`: it gets `request.toPickerJson()` on stdin and
prints the chosen id. It resolves to that id, to `null` when the program fails
or prints an id that was not offered, and to `undefined` when the program
cannot be started (exit status 126 or 127), so the portal asks instead.
Cancelling `context` kills the program and everything it started.

```ts
COMPOSITOR.portal.onSourcePick((request, context) =>
  COMPOSITOR.portal.runPicker(['my-picker'], request, context),
);
```

The default config asks shoji-bar-4 this way (`shoji-bar-4 pick-source`).
`COMPOSITOR.process.run` (see
[Processes & Environment](./processes-and-env.md)) does the same for any
command when more control is needed.

## Capture rate

```ts
COMPOSITOR.portal.screencast = { maxFps: 'auto' };
```

| `maxFps` | Captures |
| --- | --- |
| `"auto"` (default) | at the rate the app asks for, or every refresh if it names none |
| `"max"` | every refresh of the output |

Every captured frame costs the GPU a full-size copy, whether or not the app uses
it. With `"auto"`, OBS set to 60 fps on a 120 Hz monitor costs 60 of them a
second instead of 120. OBS then has no newer frame to choose from when its clock
and the monitor's drift apart; if a recording looks uneven, compare it with
`"max"`.

The value is read when a screencast starts: after a change, reload the config
and start the capture again. An app that reads its frame rate only once, as OBS
does, also has to start the capture again after its own setting changes.

## In a Rust config

```rust
COMPOSITOR.portal.on_source_pick(|pick| {
    if pick.request().app_id == "com.obsproject.Studio" {
        pick.choose("DP-1");
    } else {
        pick.leave_to_portal();
    }
});
```

`SourcePick` is answered with `choose(id)`, `cancel()` or `leave_to_portal()`,
right away or later, from any thread. Dropped unanswered, it is left to the
portal. `pick.on_withdrawn(...)` runs when the app gives up, and
`pick.picker_json()` gives the request for a `SHOJIWM_PORTAL_PICKER` program.

The capture rate is set with `set_screencast`:

```rust
COMPOSITOR.portal.set_screencast(ScreencastOptions {
    max_fps: ScreencastMaxFps::Auto,
});
```
