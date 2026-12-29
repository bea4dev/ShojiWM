---
sidebar_position: 5
---

# Keybindings & Pointer

## Keyboard shortcuts

`COMPOSITOR.key.bind(id, shortcut, handler, options?)` registers a
compositor-level keyboard, mouse side-button or mouse-wheel shortcut.

```ts
COMPOSITOR.key.bind('terminal', 'Super+T', () => {
  COMPOSITOR.process.spawn({command: ['kitty']});
});
```

| Argument | Type | Meaning |
| --- | --- | --- |
| `id` | `string` | Unique name (shown in help UIs). Re-binding the same id replaces it. |
| `shortcut` | `string` | Modifier+key notation, e.g. `"Super+Shift+Left"` |
| `handler` | `() => void` | Called when the shortcut fires |
| `options` | `{on?: "press" \| "release", within?: number, transparent?: boolean, nonConsuming?: boolean, inhibited?: boolean}` | When to fire — defaults to `"press"`. `within`: see [tap bindings](#tap-bindings-on-release) |

### Shortcut syntax

Combine modifiers and a key with `+`:

- **Modifiers:** `Super`, `Ctrl`, `Shift`, `Alt`
- **Keys:** letters (`T`, `Q`), arrows (`Left`, `Right`, `Up`, `Down`),
  function keys (`F`), etc.
- **Key codes:** `code:<xkb keycode>` names the physical key, whatever the
  layout puts on it; the code is the evdev code plus 8, as `wev` prints it.
  On a layout whose number row gives symbols without Shift (French AZERTY),
  `Super+code:10` to `Super+code:19` still mean the keys marked 1 to 0.
- **Mouse buttons:** `MouseLeft` (`BTN_LEFT`, 272), `MouseRight` (`BTN_RIGHT`,
  273), `MouseMiddle` (`BTN_MIDDLE`, 274), and the side buttons `MouseBack`
  (`BTN_SIDE`, 275) and `MouseForward` (`BTN_EXTRA`, 276). Names are
  case-insensitive and use the default `on: "press"` phase. Release-only
  button bindings are rejected.
- **Mouse wheel:** `WheelScrollUp`, `WheelScrollDown`, `WheelScrollLeft`,
  `WheelScrollRight`. Wheel shortcuts fire on discrete mouse-wheel events;
  touchpad scrolling remains continuous and is forwarded normally. Wheel
  shortcuts use the default `on: "press"` phase.

```ts
COMPOSITOR.key.bind('close', 'Super+Q', () => focused?.close());
COMPOSITOR.key.bind('move-tile-left', 'Super+Shift+Left', () => moveTile(-1));
COMPOSITOR.key.bind('screenshot', 'Super+P', () => {
  COMPOSITOR.process.spawn({command: 'hyprshot -m region --raw | swappy -f -'});
});
COMPOSITOR.key.bind('focus-left', 'Super+WheelScrollUp', () => focusTile(-1));
COMPOSITOR.key.bind('focus-right', 'Super+WheelScrollDown', () => focusTile(1));
COMPOSITOR.key.bind('focus-left-button', 'Super+MouseBack', () => focusTile(-1));
COMPOSITOR.key.bind('focus-right-button', 'Super+MouseForward', () => focusTile(1));
```

Side-button bindings require the configured modifiers to match exactly. For
example, `Super+MouseForward` leaves plain `MouseForward` available to the
focused application or game. A matched binding consumes both the press and its
release, even if the modifier is released first, and does not trigger a bare
modifier tap binding. System side-button shortcuts do not run while the session
is locked or a modal input grab is held.

### Tap bindings (`on: "release"`)

Binding a bare modifier with `{on: "release"}` makes it a **tap** — it fires when
the key is released, but only if no other key/button was pressed in between. The
default config uses this to open a launcher on a quick `Super` tap, while still
allowing `Super` to act as a modifier for other shortcuts.

```ts
COMPOSITOR.key.bind('launcher-tap', 'Super', openLauncher, {on: 'release'});
```

A key down for more than a minute no longer counts as pressed, so that a release
the compositor never received (a KVM switch, an unplugged keyboard) cannot block
tap bindings for good. A key really held that long does not cancel a tap either.

Add `within` (milliseconds) to fire only on a quick tap. Holding the modifier
longer, for a drag or while
[ignoring a game's pointer lock](./cursor.md#ignoring-app-pointer-locks),
then no longer opens the launcher on release. The default config uses 300 ms.

```ts
COMPOSITOR.key.bind('launcher-tap', 'Super', openLauncher, {on: 'release', within: 300});
```

### Releasing a modifier after a chord (`transparent`)

A tap binding stays quiet when the modifier was held for something else. Add
`transparent: true` to fire whenever the modifier goes up, after a chord too.
A window switcher opened on `Alt+Tab` commits its choice this way when `Alt`
is let go:

```ts
COMPOSITOR.key.bind('switcher-next', 'Alt+Tab', () => switcher.next());
COMPOSITOR.key.bind('switcher-commit', 'Alt', () => switcher.commit(), {
  on: 'release',
  transparent: true,
});
```

It fires once the keyboard's modifier state no longer has the modifier,
whatever took it away: the key's release (with both `Alt` keys down, the
second one), or a virtual keyboard clearing it without a key event, as
`wtype -M alt -k Tab -m alt` does. A bare tap fires it too. `within` does not
apply. Like other bindings it does not fire while the session is locked or an
input grab takes the keyboard. In Rust it is `KeyBindOptions::new().on_release().transparent()`.

It fires after every use of the modifier, not only the chord you have in mind:
a `Shift` binding fires after each capital letter, an `Alt` one after an
Alt+drag of a window. Have the handler do nothing when there is nothing to
finish, such as a switcher that is not open.

### Repeating and locked bindings

`repeat: true` fires the handler again while the key is held, after the
keyboard's `repeatDelay` and then `repeatRate` times a second (see
[Input](./input.md)). Pressing any other key stops it. `locked: true` lets the
binding fire while the session is locked, where every other binding is
swallowed by the lock screen; use it for volume, brightness and media keys.
Both need a key and the default `on: "press"` phase, so mouse buttons, wheel
directions and taps are rejected.

```ts
COMPOSITOR.key.bind('volume-up', 'XF86AudioRaiseVolume', raiseVolume, {locked: true, repeat: true});
```

Inside the handler, `COMPOSITOR.key.isRepeat()` (`COMPOSITOR.key.is_repeat()`
in Rust) is true when it runs for the held key's repeat and false for the
press, so one binding can act on the press alone or treat repeats differently.
Read it in the handler's synchronous part: after an `await` the handler has
returned and it reads false.

In Rust the same options go through `bind_with`:

```rust
COMPOSITOR.key.bind_with(
    "volume-up",
    "XF86AudioRaiseVolume",
    KeyBindOptions::new().locked().repeat(),
    || COMPOSITOR.process.spawn(Command::exec(["wpctl", "set-volume", "@DEFAULT_SINK@", "5%+"])),
);
```

### Leaving the event to the client (`nonConsuming`)

A binding takes its key or button: the focused client never sees it.
`nonConsuming: true` runs the handler and still delivers the key or the button
to the client it was meant for, so a config can watch a press without
taking it, for example close a menu it shows on `Escape` while the window
behind still gets `Escape`, or note left clicks:

```ts
COMPOSITOR.key.bind('dismiss-menu', 'Escape', () => menu.close(), {nonConsuming: true});
COMPOSITOR.key.bind('note-click', 'MouseLeft', () => idle.reset(), {nonConsuming: true});
```

It applies to keys, on press or release, and to mouse buttons. A bare modifier
tap and a wheel direction have no client event to leave and are rejected. In
Rust it is `KeyBindOptions::new().non_consuming()`.

Like every binding, it fires only when the modifiers held are exactly the
shortcut's: `MouseLeft` hears clicks with no modifier held, not Shift+click or
Ctrl+click, which need bindings of their own. A key reaches the client before
the handler runs, a mouse button after it. While an `Auto` SSD `<Popup>` is
open, `Escape` closes it before any binding sees the key, so an `Escape`
binding does not run and the client does not get the key.

### Clients that capture the keyboard (`inhibited`)

A client can ask the compositor to leave all keys to it while it has keyboard
focus (`zwp_keyboard_shortcuts_inhibitor_v1`): remote desktops, virtual
machines and game streaming clients such as Moonlight do so to capture the
keyboard. ShojiWM grants the request. While that client is focused, no key
binding and no modifier tap fires, `Super+Shift+Q` and `Super+Shift+R`
included, and the keys reach the client. Only VT switching (`Ctrl+Alt+F1`…
`F12`) stays, and focusing another window with the mouse ends it. Mouse
bindings are not affected.

`inhibited: true` keeps a binding firing for such a client, so it can be the
way out by keyboard:

```ts
// The launcher takes keyboard focus, and with it the keys, from the client.
COMPOSITOR.key.bind('launcher', 'Super+Space', () => {
  COMPOSITOR.process.spawn({command: ['fuzzel']});
}, {inhibited: true});
```

It applies to keys and modifier taps, and is rejected on mouse buttons and the
wheel. In Rust it is `KeyBindOptions::new().inhibited()`.

### Quit and reload

`Super+Shift+Q` (quit) and `Super+Shift+R` (reload the config) are built into
the compositor. `COMPOSITOR.key.builtin` turns them off, and
`COMPOSITOR.quit()` and `COMPOSITOR.reload()` do the same from a handler. To quit
with another key, for example:

```ts
COMPOSITOR.key.builtin = {
  quit: false, // Super+Shift+Q
  reload: true, // Super+Shift+R
};
COMPOSITOR.key.bind('quit', 'Super+Ctrl+Q', () => COMPOSITOR.quit());
```

- Both are on unless set to `false`. The default config writes them out, so that
  they are easy to find.
- One that is off is a key like any other: it reaches your bindings and the
  focused window.
- If ShojiWM starts with a config that fails to load, both are on.
- They do not work while a client
  [captures the keyboard](#clients-that-capture-the-keyboard-inhibited), or on
  the lock screen. During an [input grab](#input-grab), those that are on do.
- With `reload: false`, a failed reload keeps the running config, and with it the
  setting. Run `shoji_wm --reload` in a terminal to apply the fix.
- `COMPOSITOR.quit()` and `COMPOSITOR.reload()` throw while the config loads. Call
  them from a handler.

In Rust these are `COMPOSITOR.key.set_builtin(BuiltinShortcuts { .. })`,
`COMPOSITOR.quit()` and `COMPOSITOR.reload()`.

Both actions are also available from the command line, so a status bar or a
script can trigger them:

```sh
shoji_wm --quit     # or -q
shoji_wm --reload   # or -r
```

The command talks to the running compositor over the socket named by
`SHOJIWM_SOCKET`, which ShojiWM exports to everything it starts. It also exports
the socket to the systemd/D-Bus activation environment in TTY sessions, or when
nested publication is enabled with `SHOJI_PUBLISH_ACTIVATION_ENV=1`. Without it,
the socket is derived from `WAYLAND_DISPLAY`.

### Pressing keys from outside

`shoji_wm --key <chord>` presses and releases a chord in the running
compositor, as if it came from a keyboard: it reaches your key bindings, the
built-in `Super+Shift+Q`/`Super+Shift+R`, and then the focused window. Chords
use the binding syntax (`Super+Shift+Return`, `Ctrl+c`); the key is a keysym
looked up on the active layout, and `code:<xkb keycode>` names a key by its
code. A keysym that needs Shift on the layout gets Shift added. `--hold <ms>`
keeps the chord down that long before releasing it, which is enough for key
repeat.

```sh
shoji_wm --key Super+T
shoji_wm --key XF86AudioRaiseVolume --hold 800
printf 'key Super+T\n' | socat - UNIX-CONNECT:"$SHOJIWM_SOCKET"
printf 'key XF86AudioRaiseVolume 800\n' | socat - UNIX-CONNECT:"$SHOJIWM_SOCKET"
```

### Virtual keyboards

Tools like `wtype` use `zwp_virtual_keyboard_v1` and upload a keymap of their
own. Their keys take the same path as a keyboard's: `wtype -M logo -k space -m
logo` fires a `Super+space` binding, `wtype -k F13` a binding on `F13`, and
text they type reaches the focused window with the keymap they sent, so
characters missing from your layout still arrive. Bindings match the keysyms
of that keymap, whatever keycodes the tool chose; a `code:<xkb keycode>`
binding matches the key of your layout that carries the same keysym. While a
virtual keyboard types, the focused window runs its keymap; your layout comes
back with the next key from another keyboard or when the tool exits, and the
layout reported to the config does not change.

An input method such as fcitx5 grabs the keyboard and sends the keys it does
not handle back through a virtual keyboard of its own. Those keys go straight
to the focused window in your layout, without key bindings, since the key
already passed them on its way to the input method.

### Virtual pointers

ShojiWM offers `zwlr_virtual_pointer_manager_v1` (version 2), so
`wlrctl pointer move 100 0`, `wlrctl pointer click left` and remote desktop
servers drive the pointer through the same path as a mouse: hot corners,
pointer regions, input grabs and `bindWindowMoveModifier` all see it. A
virtual pointer created for one output maps absolute motion onto that output.
A scroll that names no `axis_source` and no `axis_discrete` reaches clients
as a mouse wheel, one notch per 15 of scroll value. A scroll that names its
source keeps it: `wlrctl pointer scroll` sends `finger`, so clients scroll it
smoothly, as from a touchpad.

## Pointer

`COMPOSITOR.pointer` configures mouse interactions handled by the compositor
itself. (For acceleration, scroll method, and other per-device tuning, use
[`COMPOSITOR.input`](./input.md).)

### Move windows with a modifier

`bindWindowMoveModifier(modifier)` lets the user drag any window by holding the
modifier and clicking anywhere on it — no need to grab the title bar.

```ts
COMPOSITOR.pointer.bindWindowMoveModifier('Super');
```

:::tip
Interactive resize hit areas are configured per-window via the
`<WindowBorder interaction={{resizeHitArea: …}}>` prop — see
[SSD Components](./components.md#windowborder).
:::

### Hot corners

`bindHotCorner(id, corner, handler, options?)` runs `handler` when the pointer
reaches a corner of the screen. The compositor watches the corner itself, so
moving the pointer anywhere else costs nothing.

```ts
COMPOSITOR.pointer.bindHotCorner('overview', 'top-left', () => {
  openWindowSwitcher();
});
```

| Option | Default | Meaning |
| --- | --- | --- |
| `output` | every output | Only this output's corner |
| `size` | `1` | Side of the square corner region, logical px |
| `delay` | `0` | Stay this many ms in the corner before `handler` runs |
| `pressure` | — | Run once the pointer is pushed this many px into the corner instead of on entering it |
| `leaveMargin` | `8` | The pointer has to move this far away before the corner can fire again |
| `ignoreWhenFullscreen` | `true` | Inactive on an output showing a fullscreen window |
| `ignoreWhileButtonHeld` | `true` | Inactive while dragging |

Only real corners count: where another monitor continues past an edge, the
pointer just crosses into it, so that corner never fires. Binding the same `id`
again replaces the corner; the returned function removes it.

`pressure` is the way to avoid triggering a corner by accident. The cursor stops
at the edge of the screen, but the compositor still sees the mouse moving, so
"keep pushing 100 px into the corner" is something you do on purpose:

```ts
COMPOSITOR.pointer.bindHotCorner('overview', 'top-left', openOverview, {pressure: 100});
```

### Pointer regions

Hot corners are built on pointer regions: rectangles placed relative to an
output that report the pointer entering and leaving them. Define one with
`defineRegion(id, options)` and receive its events with
`COMPOSITOR.event.onPointerRegion`.

```ts
// A 400 × 2 px strip at the top centre of every output
COMPOSITOR.pointer.defineRegion('top-strip', {
  anchor: 'top',
  size: {width: 400, height: 2},
  outerEdgesOnly: true,
});

COMPOSITOR.event.onPointerRegion((event) => {
  // { id, phase: "enter" | "leave" | "pressure", outputName, position, modifiers, timestamp }
  if (event.id === 'top-strip' && event.phase === 'enter') {
    showBar(event.outputName);
  }
});
```

| Option | Default | Meaning |
| --- | --- | --- |
| `size` | (required) | `{width, height}` in logical px. The part outside the output is cut off. |
| `anchor` | `"top-left"` | `"top-left"`, `"top"`, `"top-right"`, `"left"`, `"center"`, `"right"`, `"bottom-left"`, `"bottom"`, `"bottom-right"`. The region's point of that name is placed on the output's. |
| `offset` | `{x: 0, y: 0}` | Moves the region after anchoring (x right, y down) |
| `output` | every output | Only this output; otherwise each output gets its own copy |
| `outerEdgesOnly` | `false` | Disable the region on an output where an edge it touches continues into another output |
| `leaveMargin` | `0` | Once inside, the region grows by this many px before the pointer counts as leaving |
| `pressure` | — | Report `pressure` once the pointer, inside the region, has been pushed this many px against the edge of the screen (once per visit) |
| `ignoreWhenFullscreen` | `false` | Inactive on an output showing a fullscreen window |
| `ignoreWhileButtonHeld` | `false` | Inactive while a pointer button is held |

- **Placement follows the outputs.** Regions are given relative to an output,
  so they stay in place across hotplug, resolution and scale changes without
  being defined again.
- **Events come in order.** A single motion can leave one region and enter
  another; every `leave` is reported before any `enter`. Moving from one
  output's copy of a region straight into another's is a `leave` followed by
  an `enter`, each with its own `outputName`.
- **Regions are checked when the pointer moves.** A window going fullscreen
  under a still pointer reports nothing until the pointer moves again.
- **Redefining keeps the state.** `defineRegion` with an existing id replaces
  the region without a fresh `enter`. `removeRegion(id)` removes it silently
  (no `leave`).
- `onPointerRegion` runs synchronously, like key bindings: window actions in
  the handler take effect right away. Keep it short.

## Input grab

`COMPOSITOR.input.grab(handlers)` takes all input until the returned grab is
released: keys, pointer buttons, scrolling, swipes and pinches go to your handlers
instead of the clients. It is for modal UIs the compositor draws itself, such
as the default config's [Flip 3D](./default-config.md#flip-3d) switcher and
[overview](./default-config.md#overview).

```ts
const grab = COMPOSITOR.input.grab({
  onKey(event) {
    // { key: "Escape", keycode, state: "pressed" | "released", modifiers, timestamp }
    if (event.key === "Escape" && event.state === "pressed") grab.release();
  },
  onPointerMotion(event) {},  // { position, delta, outputName, modifiers }
  onPointerButton(event) {},  // { button, buttonName: "left" | ..., state, position, outputName }
  onScroll(event) {},         // { deltaX, deltaY, discreteX, discreteY, source, position }
  onSwipe(event) {},          // a GestureSwipeEvent
  onPinch(event) {},          // a GesturePinchEvent: { phase, fingers, scale, rotation, position, ... }
  onCancel(reason) {},        // "sessionLock" | "error" | "replaced"
});
```

- **Everything goes to the grab.** Key bindings do not fire while it is held,
  except the compositor's own (`Super` + `Shift` + `R` / `Q`, `Ctrl` + `Alt` +
  `F1`–`F12`). Positions are global logical pixels.
- **The pointer still moves the cursor.** Clients lose pointer focus for the
  duration (hover states clear) and get it back when the grab ends.
- **Keys held when the grab starts** deliver their release to the client that
  saw the press, as well as to the grab, so a modifier held to open the grab
  (`Super` in `Super` + `Tab`) is not left stuck in the focused window. Its
  release is also how a "hold to keep open" UI notices the user let go.
- **Key names** are xkb keysym names, as in shortcuts: `"Tab"`, `"Return"`,
  `"space"`, `"Escape"`, `"Left"`, `"Super_L"`, `"a"`.
- **The compositor ends the grab on its own** when the screen locks, when a
  handler throws, and on hot reload, so a broken config cannot keep the desktop
  unreachable. `onCancel` tells you (not on reload: that config is gone).
  Starting another grab replaces the current one, whose `onCancel` gets
  `"replaced"`.
- **A gesture belongs to where it began.** A swipe or pinch already under way
  when the grab starts keeps going to `onGestureSwipe` / `onGesturePinch` until
  the fingers lift; one that begins under the grab goes to the grab to its end.
- **Two fingers leaving a touchpad** arrive as one more `onScroll` with both
  deltas 0 and `source: "finger"`: the moment to let a view glide on.
- Touch input is not grabbed.

Calls that act on windows (`window.focus()`, activating a window through your
window manager) work in the handlers as they do in key bindings. Inside a 3D
layout, [`pickPlane`](./output-composition-reference.md#picking) finds the
plane under the pointer.
