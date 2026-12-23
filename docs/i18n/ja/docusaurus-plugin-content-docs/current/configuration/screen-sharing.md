---
sidebar_position: 4.9
---

# 画面共有

アプリが画面やウィンドウの録画、スクリーンショットを求めると、ShojiWM の
xdg-desktop-portal バックエンドが、どの出力・ウィンドウを共有するかを尋ねます。
尋ねる順番は次のとおりです。

1. 設定（`COMPOSITOR.portal.onSourcePick`）
2. `SHOJIWM_PORTAL_PICKER` のプログラム（設定されていれば。
   [インストール](../getting-started/installation.md)を参照）
3. ポータル自身のウィンドウ

どれも、次の順番のものに任せることができます。

## 設定から答える

```ts
COMPOSITOR.portal.onSourcePick((request, context) => {
  if (request.appId === 'com.obsproject.Studio') return 'DP-1';
  return undefined; // ポータルに任せる
});
```

ハンドラは要求を受け取り、答えを返します（Promise で返しても構いません）。

| 答え | 意味 |
| --- | --- |
| 要求にある出力名かウィンドウ ID | それを共有する |
| `null` | 何も共有しない（アプリの要求を断る） |
| `undefined` | ポータルの他のピッカーに任せる |

ハンドラが例外を投げたり reject したりした場合も、要求にないものを答えた場合も、
ポータルに任せます。ハンドラは1つだけで、後から呼んだ `onSourcePick` が置き換えます。
返される関数を呼ぶと登録を外せます。

要求の中身は次のとおりです。

| フィールド | 意味 |
| --- | --- |
| `kind` | `"screencast"` か `"screenshot"` |
| `appId` | 要求したアプリ。不明なら `""` |
| `prefer` | アプリがウィンドウのみを求めたときは `"window"`、それ以外は `"screen"` |
| `outputs` | `{name, description, x, y, width, height, refreshMhz}` |
| `windows` | `{id, title, appId, toplevelIdentifier}`。`id` はウィンドウスナップショットと同じ ShojiWM のウィンドウ ID。`toplevelIdentifier` は `ext-foreign-toplevel-list-v1` での識別子で、`ext-image-copy-capture-v1` でサムネイルを撮るのに使えます |
| `toPickerJson()` | `SHOJIWM_PORTAL_PICKER` 用のプログラムが受け取る形の要求 |

ハンドラは時間をかけて構いません（ユーザーがダイアログで選んでいる間など）。
その前にアプリが待つのをやめる（セッションを閉じる）と `context.signal` が
取り消されるので、そのときはダイアログを閉じてください。その後の答えは無視されます。

```ts
COMPOSITOR.portal.onSourcePick(async (request, context) => {
  const dialog = showMyDialog(request);
  context.signal.onAbort(() => dialog.close());
  return dialog.choice; // ID か null を返す Promise
});
```

## 別のプログラムに尋ねる

`COMPOSITOR.portal.runPicker(command, request, context)` は、`SHOJIWM_PORTAL_PICKER`
用に書かれたプログラムに尋ねます。プログラムは標準入力で `request.toPickerJson()` を
受け取り、選んだ ID を出力します。結果はその ID か、プログラムが失敗したり候補にない
ID を出したりした場合は `null`、プログラムを起動できなかった場合（終了ステータス 126・
127）は `undefined` で、このときはポータルが尋ねます。`context` が取り消されると、
プログラムとそれが起動したものをすべて終了させます。

```ts
COMPOSITOR.portal.onSourcePick((request, context) =>
  COMPOSITOR.portal.runPicker(['my-picker'], request, context),
);
```

既定の設定はこの方法で shoji-bar-4 に尋ねます（`shoji-bar-4 pick-source`）。
細かく制御したいときは、`COMPOSITOR.process.run`
（[プロセスと環境変数](./processes-and-env.md)を参照）で任意のコマンドに同じことができます。

## 取り込みの頻度

```ts
COMPOSITOR.portal.screencast = { maxFps: 'auto' };
```

| `maxFps` | 取り込む頻度 |
| --- | --- |
| `"auto"`（既定） | アプリが求めるレート。指定がなければ毎リフレッシュ |
| `"max"` | 出力の毎リフレッシュ |

取り込んだフレームは、アプリが使うかどうかにかかわらず、GPU で全画面のコピーが
1回かかります。`"auto"` なら、120 Hz のモニターで 60 fps に設定した OBS のコピーは
毎秒 120 回ではなく 60 回です。その分、OBS とモニターの時計がずれたときに選べる
新しいフレームはなくなります。録画が不規則に見えるときは `"max"` と比べてください。

値は画面共有や録画の開始時に読まれます。変更したら設定を再読み込みし、キャプチャを
開始し直してください。OBS のように自分のフレームレートを一度しか読まないアプリでは、
アプリ側の設定を変えたときも開始し直す必要があります。

## Rust の設定では

```rust
COMPOSITOR.portal.on_source_pick(|pick| {
    if pick.request().app_id == "com.obsproject.Studio" {
        pick.choose("DP-1");
    } else {
        pick.leave_to_portal();
    }
});
```

`SourcePick` には `choose(id)`・`cancel()`・`leave_to_portal()` のどれかで答えます。
すぐでも後からでもよく、どのスレッドからでも答えられます。答えずに破棄すると
ポータルに任せます。`pick.on_withdrawn(...)` はアプリが待つのをやめたときに呼ばれ、
`pick.picker_json()` は `SHOJIWM_PORTAL_PICKER` 用プログラムに渡す形の要求を返します。

取り込みの頻度は `set_screencast` で指定します。

```rust
COMPOSITOR.portal.set_screencast(ScreencastOptions {
    max_fps: ScreencastMaxFps::Auto,
});
```
