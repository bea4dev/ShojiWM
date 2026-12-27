---
sidebar_position: 2
---

# Lifecycle & Events

## Lifecycle hooks

Your config module is loaded when the compositor starts and re-loaded when you
edit it and press `Super` + `Shift` + `R`
([hot reload](./overview.md#hot-reload)). Two hooks let you run setup/teardown
code and **carry state across a reload**.

```ts
COMPOSITOR.onEnable((event) => {
  if (event.isReloading) {
    const saved = event.restore<MyState>('my-state');
    if (saved) applyState(saved);
  }
});

COMPOSITOR.onDisable((event) => {
  if (event.isReloading) {
    event.persist('my-state', snapshotState());
  }
});
```

- **`onEnable(listener)`** — runs after the config is applied. `event.isReloading`
  is `true` on a hot reload (vs. a fresh session). Use `event.restore<T>(key)` to
  read state saved by the previous version.
- **`onDisable(listener)`** — runs before the config is torn down. Use
  `event.persist(key, value)` to save state that the next version can restore.

This persist/restore pair is how the default config preserves its window-manager
layout (workspaces, tiling state) across edits without flicker. Both are
shorthands for `COMPOSITOR.event.onEnable` / `onDisable`.

## Debug toggles

`COMPOSITOR.debug` holds development-only switches that don't affect production
behavior.

```ts
COMPOSITOR.key.bind('fps', 'Super+Shift+F', () => {
  COMPOSITOR.debug.fpsCounter = !COMPOSITOR.debug.fpsCounter;
});
```

- **`fpsCounter: boolean`** — draws a small FPS / frame-time overlay in the
  top-left of every output.
- **`damageBlink: boolean`** — briefly tints the regions each output repainted
  (green fill with a border), for finding damage that should not be there. It
  costs nothing while off. `--damage-blink` or `SHOJI_DAMAGE_BLINK=1` at startup
  also turns it on, and this property can't turn that off.

## The event bus

`COMPOSITOR.event` is a bus of `on*` subscriptions covering window, input,
output, and layer activity. Every `on*` method returns an **unsubscribe
function**. Listeners are where you wire windows into your layout logic.

```ts
COMPOSITOR.event.onOpen((window) => {
  console.log('opened', window.id);
});

COMPOSITOR.event.onFocus((window, focused) => {
  window.animation.start(focusVar, {to: focused ? 1 : 0, duration: ms(120)});
});
```

### Window lifecycle

| Event | Fires when |
| --- | --- |
| `onOpen(window)` | A toplevel window is created |
| `onFirstCommit(window)` | The window commits its first buffer (ready to show) |
| `onFocus(window, focused)` | A window gains/loses keyboard focus |
| `onStartClose(window)` | The close sequence begins (good for close animations) |
| `onClose(window)` | The window is destroyed |

### Window requests

These fire when a client asks the compositor to change a window's state. Your
window manager decides how to honor them.

| Event | Fires when |
| --- | --- |
| `onWindowResize(event)` | An interactive resize occurs |
| `onWindowMove(event)` | An interactive move occurs |
| `onWindowMaximizeRequest(event)` | The client requests (un)maximize |
| `onWindowMinimizeRequest(event)` | The client requests minimize |
| `onWindowFullscreenRequest(event)` | The client requests (un)fullscreen |
| `onWindowActivateRequest(event)` | The client requests activation/focus |

### Input, output, and layers

| Event | Fires when |
| --- | --- |
| `onPointerMove(event)` / `onPointerMoveAsync(event)` | The pointer moves |
| `onGestureSwipe(event)` / `onGestureSwipeAsync(event)` | A multi-finger touchpad swipe progresses |
| `onGesturePinch(event)` | A touchpad pinch progresses: `scale` is 1 at the start and grows as the fingers spread. The client under the pointer gets it too, unless you [consume it](#pinches-and-clients) |
| `onPointerRegion(event)` | The pointer enters, leaves or pushes against a [pointer region](./keybindings-and-pointer.md#pointer-regions) |
| `onOutputChange(event)` | An output is added/removed/reconfigured |
| `onInputDeviceChange(...)` | The set of input devices changes (hotplug) |
| `onKeyboardFocusChange(event)` | The keyboard moves to another window, or off the windows ([details](./input.md#which-window-has-the-keyboard)) |
| `onCreateLayer(...)` / `onUpdateLayer(...)` / `onDestroyLayer(...)` | A layer-shell surface (bar/dock/wallpaper) is mapped/updated/unmapped |

### Synchronous and async input listeners

`onPointerMove`, `onGestureSwipe` and `onGesturePinch` run synchronously on the compositor input
path through the native runtime bridge. Prefer these for short handlers that
must update window management state with minimum latency. They must not perform
blocking I/O or other expensive work.

Pointer motion reaches the config at most about once per display refresh, however
fast the mouse reports: `onPointerMove`, `onPointerMoveAsync` and the `update`
phase of `onWindowMove` / `onWindowResize` get the latest position, and the
`delta` of `onPointerMove` covers all the motion since its previous event. The
latest position always arrives before any other input event, such as a button
press. Clients still receive every report.

The `onPointerMoveAsync` and `onGestureSwipeAsync` variants run on the runtime
worker, may return a `Promise`, and coalesce high-frequency input while the
runtime is busy. Use them for handlers that perform non-trivial work and can
tolerate dropped intermediate samples.

```ts
COMPOSITOR.event.onPointerMove((event) => {
  hybridWM.onPointerMove(event);
});
```

### Pinches and clients

A pinch goes to your `onGesturePinch` listeners first, then to the client under
the pointer, which may zoom or rotate with it. Call `event.consume()` on the
pinches your config uses itself, so that the client does not react as well:

```ts
COMPOSITOR.event.onGesturePinch((event) => {
  if (event.fingers !== 4) return; // two fingers zoom in the client
  event.consume();
  if (event.phase === "end" && event.scale < 0.8) openOverview();
});
```

One call covers the pinch to its end:

| Consumed on | The client gets |
| --- | --- |
| `begin` | Nothing |
| A later phase | The pinch so far, then its cancellation |
| Never | The whole pinch |

Listeners keep getting every phase either way. `consume()` only counts while the
listener runs, not after an `await` or from a timer. In Rust it is
`event.consume()` in `on_gesture_pinch`; `on_gesture_pinch_async` runs too late
to consume.

Swipes never reach clients, and a pinch that begins under an
[input grab](./keybindings-and-pointer.md#input-grab) goes to the grab alone.
