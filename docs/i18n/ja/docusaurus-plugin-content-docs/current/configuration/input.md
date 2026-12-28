---
sidebar_position: 4
---

# 入力デバイス

`COMPOSITOR.input` はキーボード・ポインター（マウス）・タッチパッドを設定します。
出力と同様に、入力デバイスのセットが変化するたびに呼ばれるファクトリーを登録し、
渡されたドラフトを変更します。

```ts
COMPOSITOR.input.configure((input, context) => {
  // すべての該当デバイスに適用されるグローバルなデフォルト
  input.global = {
    touchpad: {
      tapToClick: true,
      naturalScroll: true,
      scrollMethod: 'twoFinger',
      disableWhileTyping: true,
      scrollFactor: 0.3,
    },
    pointer: {
      pointerAccel: 0.0,
      accelProfile: 'flat',
    },
    keyboard: {
      options: 'caps:ctrl_modifier',
      repeatRate: 60,
      repeatDelay: 250,
    },
  };

  // デバイス名をキーにしたデバイスごとの上書き
  input.device['Razer Razer Blade Keyboard'] = {
    keyboard: {layout: 'us'},
  };
});
```

`input.global` はその種類の全デバイスに適用されます。`input.device[name]` は特定の
1デバイスの設定を上書きします（`null` を設定すると上書きを解除）。各値は `keyboard`・
`pointer`・`touchpad` のサブオブジェクトを持つ `InputDeviceConfig` です。

## キーボード設定

`keyboard` — `InputDeviceConfig.keyboard` オブジェクト。`rules`／`model`／`layout`／
`variant`／`options` は標準的な XKB 設定です。

| フィールド | 型 | 意味 |
| --- | --- | --- |
| `layout` | `string` | XKB レイアウト（例: `"us"`・`"jp"`・`"de"`） |
| `variant` | `string` | レイアウトのバリアント（例: `"dvorak"`） |
| `options` | `string` | XKB オプション（例: `"caps:ctrl_modifier"`・`"ctrl:nocaps"`） |
| `rules` | `string` | XKB ルールセット |
| `model` | `string` | キーボードモデル |
| `repeatRate` | `number` | 1秒あたりのキーリピート回数 |
| `repeatDelay` | `number` | キーリピート開始までの遅延（ミリ秒） |
| `numLock` | `"on" \| "off" \| "restore"` | セッション開始時の Num Lock の状態（下記参照） |

```ts
input.global = {
  keyboard: {layout: 'us', options: 'caps:ctrl_modifier', repeatRate: 60, repeatDelay: 250},
};
```

### セッション開始時の Num Lock

`numLock` は、コンポジターがこの設定を含む config を最初に適用したときに、セッションごとに
1回だけ Num Lock の状態を設定します。その後の config の再読み込みやキーボードの追加では
変更しないため、キーで切り替えた状態はそのまま残ります。

- `"on"`／`"off"`: Num Lock をオン／オフで開始します。
- `"restore"`: 前回のセッション終了時の状態で開始します。コンポジターは変更のたびに
  `$XDG_STATE_HOME/shoji_wm/num-lock`（`XDG_STATE_HOME` が未設定なら
  `~/.local/state/shoji_wm/num-lock`）に保存します。ファイルがまだ無い場合、Num Lock は
  そのままです。

`numLock` を指定しない場合、セッションは Num Lock がオフの状態で始まります。読み取るのは
`input.global.keyboard.numLock` だけです。すべてのキーボードが1つの Num Lock の状態を
共有するため、デバイスごとの値は効果がありません。

Caps Lock と Num Lock は、`numLock` の有無にかかわらず、キーマップが変わってもそのまま
残ります。別の `layout` での config の再読み込み、独自の `layout` を持つキーボードでの入力、
仮想キーボード（`wtype`）が独自のキーマップで入力した後にセッションのキーマップへ戻るとき、
のいずれでも同じです。

```ts
input.global = {
  keyboard: {numLock: 'restore'},
};
```

## ノートパソコンの蓋

`COMPOSITOR.event.onLidSwitch` は蓋の開閉を通知します。蓋を閉じている間だけ
内蔵パネルを消す設定は次のとおりです。

```ts
COMPOSITOR.event.onLidSwitch(({closed}) => {
  COMPOSITOR.output.setPower(closed ? 'off' : 'on', {output: 'eDP-1'});
});
```

通知はスケジューラーのティックで届きます。有効化や再読み込みの後の最初のティックで
現在の状態を、その後は変化のたびに通知します。蓋のスイッチが一度も報告していない間は
何も通知しないので、蓋のない機械ではこのイベントは来ません。二つのティックの間に
閉じて開いた場合はまとめられます。登録すると購読解除の関数が返ります。Rust の設定では
`COMPOSITOR.event.on_lid_switch(|lid| ...)` がすぐに呼ばれ、
`COMPOSITOR.input.lid_switch()` が最後の状態を持つシグナルです（最初の報告までは `None`）。

`initial` は、そのイベントが蓋の動きではなく、もともとの状態を伝えているときに `true` です。
スイッチが立ち上がったとき（起動時や別の VT から戻ったとき）に報告した状態や、
リロード後の設定が最初に受け取る状態がこれに当たります。ノートパソコンによっては、
蓋が開いていてもこの形で「閉じている」と報告するので、動作のきっかけには
`initial: false` のイベントだけを使ってください。

このイベントは蓋の状態を知らせるだけです。systemd-logind は `logind.conf` のとおりに
蓋に反応してサスペンドし、その順序は設定とは無関係です。蓋の動作を設定で決めるには、
蓋を logind から引き受けます。[電源と蓋](power.md)を参照してください。

## キーボードを持つウィンドウ

`COMPOSITOR.event.onKeyboardFocusChange` は、キーの送り先のウィンドウ（ウィンドウ
自身のサーフェスまたはそのポップアップ経由）を通知します。レイヤーサーフェス、ロック画面、
または何もキーボードを持たない間は `windowId: undefined` です。パネルがキーボードを
借りている間もウィンドウは `isFocused` のままですが、このイベントは実際にキーを
受け取る先を示します。

```ts
import { createIpcServer } from 'shoji_wm/ipc';

const ipc = createIpcServer();
COMPOSITOR.event.onKeyboardFocusChange(({windowId}) => {
  ipc.broadcast('keyboard-focus', windowId ?? null);
});
```

通知はスケジューラーのティックで届きます。有効化や再読み込みの後の最初のティックで
現在のウィンドウを、その後は移動のたびに通知し、二つのティックの間の移動はまとめられます。
Rust の設定では `COMPOSITOR.event.on_keyboard_focus_change(|focus| ...)` で、
`COMPOSITOR.input.keyboard_focus()` が最後の通知を持つシグナルです（`focus.window_id`）。
Rust ではこの通知に、キーボードの宛先であるウィンドウ（`is_focused` が真のウィンドウ）も
含まれます（`focus.focused_window_id`）。ウィンドウ自身のシグナルは次のフレームで変わりますが、
こちらはその時点の値です。Rust のリスナーは、このウィンドウだけが変わったときにも呼ばれます。

## ポインター（マウス）設定

`pointer` — `InputDeviceConfig.pointer` オブジェクト。

| フィールド | 型 | 意味 |
| --- | --- | --- |
| `pointerAccel` | `number` | 加速の速さ、`-1.0`〜`1.0`（`"custom"` では無視） |
| `accelProfile` | `"adaptive" \| "flat" \| "custom"` | 加速カーブ（`"flat"` は等倍・加速なし、`"custom"` は `customAccel` のカーブ） |
| `customAccel` | `InputCustomAccel` | カスタムプロファイルのカーブ（下記） |
| `naturalScroll` | `boolean` | スクロール方向を反転 |
| `leftHanded` | `boolean` | 左右ボタンを入れ替え |
| `middleEmulation` | `boolean` | 左＋右で中クリックをエミュレート |

```ts
input.global = {pointer: {accelProfile: 'flat', pointerAccel: 0.0}};
```

### カスタム加速カーブ

`accelProfile: "custom"` は libinput のカスタムプロファイルです。カーブを点列で指定すると、
ShojiWM はそれをそのまま libinput に渡します。`customAccel` には動きの種類ごとにカーブを
指定でき、どれも省略できます。

| フィールド | 動き |
| --- | --- |
| `motion` | ポインターの移動 |
| `scroll` | スクロール（ホイール、タッチパッド） |
| `fallback` | 自分のカーブがないすべての動き |

カーブは `{step, points}` です。`points[i]` はデバイス速度 `i * step`（デバイス単位/ミリ秒）
でのポインター速度で、点の間は libinput が補間します。点は 2〜64 個で各値は 0〜10000、
`step` は 0 より大きく 10000 以下です。この範囲外のカーブや `NaN` を含むカーブは、ログに警告を
出して使われません。有効なカーブが1つもなければ、デバイスの加速は元のままです。値をマウスの
DPI に合わせるのは利用者側の役目です。

```ts
input.global = {
  pointer: {
    accelProfile: 'custom',
    customAccel: {
      // ゆっくりならほぼ等倍、速いと 2 倍強。
      motion: {step: 0.5, points: [0, 0.5, 1.1, 1.9, 2.9, 4.1, 5.5, 7.5]},
    },
  },
};
```

デバイスごとの `customAccel` は global のものを丸ごと置き換えます。libinput 1.23 以上が
必要です。カーブを編集できるシェルは、IPC ソケット（`shoji_wm/ipc` の `createIpcServer()`。
[プロセスと環境変数](./processes-and-env.md)を参照）で config に送り、config がそれをここに
設定します。

## タッチパッド設定

`touchpad` — `TouchpadInputConfig`。**上記のポインター設定を継承する**ため、すべての
`pointer` フィールドがここでも有効で、さらに以下が加わります。

| フィールド | 型 | 意味 |
| --- | --- | --- |
| `tapToClick` | `boolean` | パッドをタップしてクリック |
| `tapButtonMap` | `"leftRightMiddle" \| "leftMiddleRight"` | 複数指タップ → ボタンの割り当て |
| `clickMethod` | `"buttonAreas" \| "clickfinger"` | 物理クリックのボタン対応方式 |
| `scrollMethod` | `"none" \| "twoFinger" \| "edge" \| "onButtonDown"` | スクロールの発生方法 |
| `scrollFactor` | `number` | スクロール速度の倍率 |
| `disableWhileTyping` | `boolean` | タイプ中はパッドを無視 |

…に加えて、すべてのポインターフィールド（`pointerAccel`・`accelProfile`・`customAccel`・
`naturalScroll`・`leftHanded`・`middleEmulation`）も使えます。

```ts
input.global = {
  touchpad: {
    tapToClick: true,
    naturalScroll: true,
    scrollMethod: 'twoFinger',
    scrollFactor: 0.3,
    disableWhileTyping: true,
  },
};
```

## デバイスの読み取りと対象指定

ファクトリーの第2引数（およびコントローラ自身）は接続中のデバイスを公開するため、
種類に応じて条件付きで設定を適用できます。

| メンバー | 返り値 |
| --- | --- |
| `devices` | `InputDeviceInfo[]` |
| `current` | `Record<string, InputDeviceInfo>` |
| `get(key)` | `InputDeviceInfo \| undefined` |
| `find(predicate)` | 最初に一致したデバイス |
| `configure(factory)` | 設定ファクトリーを登録 |
| `reconfigure()` | 全ファクトリーを即時再実行 |

各 `InputDeviceInfo` は `key`・`name`・任意の `vendor`／`product`、そして `kind`
フラグオブジェクト（`keyboard`・`pointer`・`touchpad`・`touch`・`tabletTool`・
`tabletPad`・`gesture`・`switch`）を持ちます。

```ts
COMPOSITOR.input.configure((input, ctx) => {
  for (const device of ctx.devices) {
    if (device.kind.touchpad) {
      input.device[device.key] = {touchpad: {scrollMethod: 'twoFinger'}};
    }
  }
});
```
