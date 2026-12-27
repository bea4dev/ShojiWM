---
sidebar_position: 2
---

# ライフサイクルとイベント

## ライフサイクルフック

設定モジュールはコンポジター起動時に読み込まれ、編集して `Super` + `Shift` + `R` を
押すと再読み込みされます（[ホットリロード](./overview.md#ホットリロード)）。
2つのフックで初期化／後始末のコードを実行でき、**リロードをまたいで状態を
引き継ぐ**ことができます。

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

- **`onEnable(listener)`** — 設定が適用された後に実行されます。`event.isReloading` は
  ホットリロード時に `true`（新規セッションとの区別）。`event.restore<T>(key)` で前の
  バージョンが保存した状態を読めます。
- **`onDisable(listener)`** — 設定が破棄される前に実行されます。`event.persist(key,
  value)` で次のバージョンが復元できる状態を保存します。

この persist／restore のペアは、デフォルト設定がウィンドウマネージャのレイアウト
（ワークスペース、タイル状態）を編集をまたいでちらつきなく保持するために使っている
仕組みです。どちらも `COMPOSITOR.event.onEnable` / `onDisable` のショートハンドです。

## デバッグトグル

`COMPOSITOR.debug` は本番動作に影響しない開発専用のスイッチを持ちます。

```ts
COMPOSITOR.key.bind('fps', 'Super+Shift+F', () => {
  COMPOSITOR.debug.fpsCounter = !COMPOSITOR.debug.fpsCounter;
});
```

- **`fpsCounter: boolean`** — 各出力の左上に小さな FPS／フレーム時間オーバーレイを
  描画します。
- **`damageBlink: boolean`** — 各出力で再描画した領域を一瞬だけ色付けします
  （緑の塗りと枠）。不要なダメージを見つけるためのもので、オフの間はコストがかかりません。
  起動時に `--damage-blink` か `SHOJI_DAMAGE_BLINK=1` を指定した場合も有効になり、
  そのときはこのプロパティではオフにできません。

## イベントバス

`COMPOSITOR.event` は、ウィンドウ・入力・出力・レイヤーの動きをカバーする `on*`
購読のバスです。すべての `on*` メソッドは**解除関数**を返します。リスナーは、ウィンドウを
レイアウトロジックに結びつける場所です。

```ts
COMPOSITOR.event.onOpen((window) => {
  console.log('opened', window.id);
});

COMPOSITOR.event.onFocus((window, focused) => {
  window.animation.start(focusVar, {to: focused ? 1 : 0, duration: ms(120)});
});
```

### ウィンドウのライフサイクル

| イベント | 発火タイミング |
| --- | --- |
| `onOpen(window)` | トップレベルウィンドウが作成されたとき |
| `onFirstCommit(window)` | 最初のバッファをコミットしたとき（表示可能になった） |
| `onFocus(window, focused)` | キーボードフォーカスを得た／失ったとき |
| `onStartClose(window)` | 閉じるシーケンスが始まったとき（閉じるアニメーションに最適） |
| `onClose(window)` | ウィンドウが破棄されたとき |

### ウィンドウからの要求

クライアントがコンポジターにウィンドウ状態の変更を求めたときに発火します。どう応じるかは
あなたのウィンドウマネージャが決めます。

| イベント | 発火タイミング |
| --- | --- |
| `onWindowResize(event)` | インタラクティブなリサイズが起きたとき |
| `onWindowMove(event)` | インタラクティブな移動が起きたとき |
| `onWindowMaximizeRequest(event)` | クライアントが最大化／解除を要求 |
| `onWindowMinimizeRequest(event)` | クライアントが最小化を要求 |
| `onWindowFullscreenRequest(event)` | クライアントがフルスクリーン／解除を要求 |
| `onWindowActivateRequest(event)` | クライアントがアクティブ化／フォーカスを要求 |

### 入力・出力・レイヤー

| イベント | 発火タイミング |
| --- | --- |
| `onPointerMove(event)` / `onPointerMoveAsync(event)` | ポインターが移動したとき |
| `onGestureSwipe(event)` / `onGestureSwipeAsync(event)` | マルチフィンガースワイプが進行したとき |
| `onGesturePinch(event)` | タッチパッドのピンチが進行したとき。`scale` は開始時が 1 で、指を広げると大きくなります。[消費](#ピンチとクライアント)しない限り、ポインターの下のクライアントにも届きます |
| `onPointerRegion(event)` | [ポインター領域](./keybindings-and-pointer.md#ポインター領域)にポインターが入った・出た・押し込んだとき |
| `onOutputChange(event)` | 出力が追加／削除／再構成されたとき |
| `onInputDeviceChange(...)` | 入力デバイスのセットが変わったとき（ホットプラグ） |
| `onKeyboardFocusChange(event)` | キーボードが別のウィンドウへ、またはウィンドウ以外へ移ったとき（[詳細](./input.md#キーボードを持つウィンドウ)） |
| `onCreateLayer(...)` / `onUpdateLayer(...)` / `onDestroyLayer(...)` | レイヤーシェルサーフェス（バー／ドック／壁紙）がマップ／更新／アンマップされたとき |

### 同期・非同期の入力リスナー

`onPointerMove`・`onGestureSwipe`・`onGesturePinch` は、ネイティブランタイムブリッジを通じて
コンポジターの入力経路上で同期実行されます。ウィンドウ管理状態を最小遅延で更新する
短いハンドラではこちらを推奨します。ブロッキング I/O や重い処理は行わないでください。

ポインターの移動が設定に届くのは、マウスの報告レートに関わらずディスプレイの
リフレッシュごとに最大1回程度です。`onPointerMove`、`onPointerMoveAsync`、および
`onWindowMove` / `onWindowResize` の `update` フェーズには最新の位置が渡され、
`onPointerMove` の `delta` は前回のイベントからの移動量をすべて含みます。ボタン押下
などの他の入力イベントより前に、必ず最新の位置が届きます。クライアントには従来どおり
すべての報告が届きます。

`onPointerMoveAsync` と `onGestureSwipeAsync` はランタイムワーカーで実行され、
`Promise` を返せます。ランタイムが処理中の場合、高頻度な入力は途中のサンプルが
まとめられます。重い処理を行い、中間サンプルの欠落を許容できる場合に使用してください。

```ts
COMPOSITOR.event.onPointerMove((event) => {
  hybridWM.onPointerMove(event);
});
```

### ピンチとクライアント

ピンチは先に `onGesturePinch` のリスナーへ、続いてポインターの下のクライアントへ届き、
クライアントはズームや回転に使います。設定側で使うピンチでは `event.consume()` を呼び、
クライアントが同時に反応しないようにします。

```ts
COMPOSITOR.event.onGesturePinch((event) => {
  if (event.fingers !== 4) return; // 2本指はクライアントのズーム
  event.consume();
  if (event.phase === "end" && event.scale < 0.8) openOverview();
});
```

一度呼べば、そのピンチの最後まで有効です。

| 消費した時点 | クライアントに届くもの |
| --- | --- |
| `begin` | なし |
| それ以降 | そこまでのピンチと、その取り消し |
| 消費しない | ピンチ全体 |

どの場合も、リスナーにはすべての段階が届きます。`consume()` はリスナーの実行中だけ
有効で、`await` の後やタイマーから呼んでも効果はありません。Rust では
`on_gesture_pinch` の `event.consume()` です。`on_gesture_pinch_async` は実行が遅いため
消費できません。

スワイプはクライアントに届きません。[入力グラブ](./keybindings-and-pointer.md#入力グラブ)中に
始まったピンチは、グラブだけに届きます。
