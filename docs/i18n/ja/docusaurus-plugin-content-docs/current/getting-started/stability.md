---
sidebar_position: 2
---

# バージョンと互換性

ShojiWM は 1.0.0 から [セマンティック バージョニング](https://semver.org/lang/ja/)
に従います。設定は ShojiWM の API を使って書くプログラムなので、バージョン番号はその
互換性を表します。1.0 で動く設定は、それ以降の 1.x でもそのまま動きます。

## 互換性を保つもの

| 対象 | 1.x のあいだ保つもの |
| --- | --- |
| TypeScript の設定 API | `shoji_wm`、`shoji_wm/types`、`shoji_wm/ipc` が公開しているものと、その動作 |
| IPC | `createIpcServer()` の通信形式と、デフォルト設定が提供するメソッドとイベント（[デフォルト設定](../configuration/default-config.md)を参照） |
| コマンドライン | `shoji_wm --help` に載っているオプションと、対応する環境変数 |

関数、props、オプション、IPC のフィールドは、マイナーリリース（1.1、1.2 など）で
増えることがあります。知らない IPC のフィールドは無視してください。

何かを廃止するときは、先に `@deprecated` を付けます（エディタに表示されます）。
実際に削除するのは早くても 2.0 です。

## 対象外のもの

次のものはどのリリースでも変わることがあります。変わったときは
[変更履歴](https://github.com/bea4dev/ShojiWM/blob/main/CHANGELOG.md)に書きます。

- **Rust API**: `shojiwm_lib` と `shojiwm_rs`。Rust で書いた設定や、ほかの言語用の
  ランタイムも含みます。
- **ドキュメントに「実験的機能」とあるもの**: HDR 出力など。
- **デフォルト設定の見た目と操作感**: 色、大きさ、アニメーション、キー割り当て。
  `~/.config/shojiwm` にある自分用のコピーが勝手に変わることはありません。
- **`@internal` のもの**、ログの文面、`SHOJI_*_DEBUG` の環境変数。

明らかな不具合の修正で動作が変わることはあります。それ以外の理由で 1.x への更新によって
設定が動かなくなったら、それも不具合です。
[報告](https://github.com/bea4dev/ShojiWM/issues)をお願いします。
