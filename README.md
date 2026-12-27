# memos-tui

セルフホストの [Memos](https://github.com/usememos/memos) を、端末（TUI）で日付ごとに閲覧するツールです。
日付の移動、カレンダーでの日付選択、画像の表示に対応します。

## インストール

```bash
cargo install --git https://github.com/onisi/memos-tui
```

## 設定

環境変数で指定します。

| 変数 | 必須 | 内容 |
|---|---|---|
| `MEMOS_TOKEN` | はい | 個人アクセストークン（`memos_pat_...`） |
| `MEMOS_HOST` | いいえ | 既定は `https://memos.nkonlab.net` |

トークンは、シェルの設定にベタ書きせず、暗号化したファイルから読むことを勧めます。

```bash
export MEMOS_TOKEN="$(gpg --quiet --decrypt ~/.config/memos/token.gpg)"
memos
```

## 操作

| キー | 動作 |
|---|---|
| `]` / `[` | 翌日 / 前日 |
| `}` / `{` | 翌月 / 前月 |
| `t` | 今日 |
| `c` | 日付選択（カレンダー） |
| `↑` `↓`（`k` `j`） | メモの選択 |
| `g` | この日を再取得 |
| `q` | 終了 |

カレンダーでは、`←` `→` で日、`↑` `↓` で週、`PgUp` `PgDn` で月を移動し、`Enter` で決定します。

## 動作の仕組み

- 表示する日の前後を含む範囲だけを、サーバー側の `filter` で取得します。全件は取得しません。
- 取得した日は、キャッシュに保持します。
- 画像は、選択中のメモに添付された最初の画像を、端末の画像プロトコル（kitty、iTerm2、sixel など）で表示します。対応しない端末では、ハーフブロックで描画します。

## 注意

- Memos の時刻フィルタの書き方は、版によって異なります。3 つの形を順に試し、動いた形を覚えます。
- 添付ファイルの URL（`/file/<name>/<filename>`）は仮定です。違う場合は `src/api.rs` の `attachment_url` を直してください。

## ライセンス

MIT
