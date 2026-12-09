# マシンの中の操作（段階 1d）

段階 1d では、PTY セッション、ファイル、データプレーンの入口と短い期限のトークン、Lease を作る（[計画](../plan.md#1dマシンの中の操作)）。
完了条件は、towa-api を再起動しても端末が切れないこと、切断したあと続きの出力から再開できることである。

## 流れ

上位層は、towa-api から短い期限のトークンをもらい、towa-node のデータプレーン（`towa.node.v1.Data`）に直接つなぐ。
towa-api は、流れの途中にいない。
そのため、towa-api を再起動しても、開いている端末は切れない。

```
上位層 ──HTTPS──▶ towa-api   POST /v1/machines/{id}/connect → {endpoint, token}
上位層 ──gRPC───▶ towa-node（Data） ──vsock / Unix──▶ towa-guest-agent
```

## データプレーンのトークン

towa-node は、towa-api に問い合わせずにトークンを確かめる。
towa-api が落ちているあいだも、つなぎ直せるようにするためである。

- **形**：`towa_dp_<クレームの JSON の base64url>.<署名の base64url>`。署名は Ed25519 で、クレームのバイト列そのものに対して付ける（JSON を組み直してから確かめない）。
- **クレーム**：版、Machine の ID、ノードの `node_id`、許す操作（`exec`、`files`）、期限、発行の時刻、発行元のトークンの ID と権限の元の Principal（監査用）。
- **期限**：発行から 60 秒。期限を見るのは流れを開くときだけで、開いた流れは期限で切らない。端末を長く開いたままにでき、完了条件にも合う。
- **鍵**：towa-api が秘密鍵を持ち、towa-node には公開鍵だけを置く（設定の `data_public_keys`。差し替えのために複数持てる）。ノードが破られても、ほかのノード向けのトークンは作れない。鍵は `towa-api keygen` で作る。
- **ノードが確かめること**：署名、期限（時計のずれを 30 秒まで許す）、`node_id` が自分のものであること、要求の `machine_id` がクレームの Machine であること、操作が許されていること。
- 段階 1a からの固定の鍵（`data_token_file`）はなくす。残すと、署名つきトークンを迂回する入口になる。

発行は `POST /v1/machines/{id}/connect` で行う。

- 新しい scope `machines:exec` が要る。exec もファイルも、マシンの root としての操作なので、`machines:read` や `machines:write` だけのトークンでは取れない。
- Project の役割は member 以上とする。
- 届かない Machine は `404` で答える。
- 冪等キーの対象にしない（応答のトークンを記録に残さないため）。
- 発行をイベント（`machine.connect`）にする。

API のトークンを取り消しても、そのトークンから発行したデータプレーンのトークンで開いている流れは切れない。
新しく流れを開くことは、期限（60 秒）が過ぎればできなくなる。
SSE の流れ（取り消しで終わる）とは違う。

## PTY セッション

PTY セッションは、`tty` を付けた exec である。
exec と同じく、towa-guest-agent が ID と出力のバッファを持ち、接続が切れても動き続け、`attach` で位置を指定して続きを読める。

- `ExecStart.tty` で端末の大きさと `TERM` を渡す。出力は一本（`stdout`）にまとまる。
- `resize` で大きさを変える。大きさは、最後に大きさを送ったクライアントのものになる。
- つなぎ直したとき（tty の `attach`）、towa-guest-agent は大きさを一度変えてから戻し、全画面のプログラムに描き直させる。二つの変更のあいだに少し間を置く（続けて変えると、プログラムが最後の大きさだけを見て、元と同じなので描き直さないことがある）。
- 画面の状態（vt100 の変換）、コマンドの待ちの検出、終了コード（OSC 133）は持たない。上位層（towa-mcp など）の責務とする（2026-12-09 に決定）。
- tty の `close_stdin` は、端末の EOF（`VEOF`、ふつうは Ctrl-D）を送る。
- PTY の master の `EIO` は、誤りではなく終わりとして扱う。

古い towa-guest-agent は、`tty` を知らずに捨て、tty なしの exec として始めてしまう（proto3 は知らないフィールドを捨てる）。
そこで、towa-guest-agent は `Hello` の capabilities で `exec.tty` と `files` を申告し、towa-node は申告していないゲストへの要求を `UNSUPPORTED` で断る。

## ファイル

データプレーンに、読み、書き、stat を加える。
ほかの操作（一覧、消す、移す）は exec でできる。

- **読み**：位置と長さを指定し、流れで受け取る。
- **書き**：最初のメッセージで、パス、モード、持ち主のユーザーを渡し、続けて中身を流す。towa-guest-agent は同じディレクトリの一時ファイルに書き、fsync してから rename する（途中で切れても、半端なファイルが残らない）。
- **stat**：大きさ、種類、モード、持ち主、更新の時刻。
- パスは絶対パスにする。towa-guest-agent は root として操作する（マシンの root への操作として、境界はマシンそのものである）。

## 同時の流れの上限

towa-node は、マシンごとに同時に開ける流れを 64 本までにする（[ランタイムの class](runtime-classes.md) で約束した件）。
超えたら `NO_CAPACITY` で断る。

## Lease

Lease は「このマシンを使っている」という期限つきの宣言である。

- `POST /v1/machines/{id}/leases`（期限の秒数と、表示用のメモ）、`PUT /v1/leases/{id}`（延長）、`DELETE /v1/leases/{id}`（返す）。Machine の表示に、期限内の Lease を並べる。
- 期限は読むときに比べる。掃除のタスクは作らない。
- 段階 1d には、Lease を使う側がない。使うのは、使われていないマシンを止める仕組み（段階 1f の suspend）である。
- 計画にある暗黙の Lease（接続中のセッションと実行中の exec）は、使う側ができる段階 1f で、ノードに問い合わせて数える。観測した状態に流れの数を入れると、exec のたびに状態が変わり、イベントが出続けるためである。

## CLI

CLI（`towa`）は、exec、シェル、ファイルの操作で、towa-api からトークンをもらってから、ノードのデータプレーンに直接つなぐ。
段階 1c の「API だけを呼ぶ」から変わる。

- `towa exec MACHINE -- ARGV...`、`towa shell MACHINE`（端末を raw にして PTY セッションを開く）、`towa attach MACHINE EXEC_ID --offset N`、`towa file get|put|stat`。

## 段階 1d でやらないこと

- ノードのプロトコルの mTLS と、ホストをまたぐデータプレーンの接続（TLS の証明書、宛先の解決）。どちらも、ノードが複数になる段階 4 で作る。段階 1d のデータプレーンは、towa-node と同じホストからつなぐ。
- ブラウザから直接つなぐ形（gRPC-Web や WebSocket）。上位層が中継する。
- ポートの転送（計画の未決事項）。
