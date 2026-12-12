# マシンの中の操作（段階 1d）

段階 1d では、PTY セッション、ファイル、データプレーンの入口と短い期限のトークン、Lease を作る（[計画](../plan.md#1dマシンの中の操作)）。
ポートの転送は、そのあとに足した。
完了条件は、towa-api を再起動しても端末が切れないこと、切断したあと続きの出力から再開できることである。

2026-12-09 に、次を実装のとおりとすることを確かめた。

- Lease は Machine の表示に入れず、`GET /v1/machines/{id}/leases` で一覧する。
- API のトークンを取り消しても、そこから発行したデータプレーンのトークンで開いている流れは切らない。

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
- **クレーム**：版、Machine の ID、ノードの `node_id`、許す操作（`exec`、`files`、`port`）、期限、発行の時刻、発行元のトークンの ID と権限の元の Principal（監査用）。
- **期限**：発行から 60 秒。期限を見るのは流れを開くときだけで、開いた流れは期限で切らない。端末を長く開いたままにでき、完了条件にも合う。
- **鍵**：towa-api が秘密鍵を持ち、towa-node には公開鍵だけを置く（設定の `data_public_keys`。差し替えのために複数持てる）。ノードが破られても、ほかのノード向けのトークンは作れない。鍵は `towa-api keygen` で作る。
- **ノードが確かめること**：署名、期限（時計のずれを 30 秒まで許す）、`node_id` が自分のものであること、要求の `machine_id` がクレームの Machine であること、操作が許されていること。
- 段階 1a からの固定の鍵（`data_token_file`）はなくす。残すと、署名つきトークンを迂回する入口になる。

発行は `POST /v1/machines/{id}/connect` で行う。

- 新しい scope `machines:exec` が要る。exec もファイルも、マシンの root としての操作なので、`machines:read` や `machines:write` だけのトークンでは取れない。
- `port` だけを求めるときは、`machines:port` か `machines:exec` のどちらかがあれば発行する（[ポートの転送](#ポートの転送)）。`machines:port` だけのトークンには、`exec` と `files` を含むトークンを発行しない。
- Project の役割は member 以上とする。役割が足りない Machine は、ほかの API と同じく、届かない Machine と同じ `404` で答える。
- 本文の `ops` で、許す操作を `exec`、`files`、`port` から選ぶ。省くと `exec` と `files` になる（`port` を足す前と同じ）。CLI は、使う操作だけを求める。
- 応答は `{endpoint, token, expires_ms, ops}` である。`endpoint` は、ノードが `Hello` で知らせたデータプレーンの宛先（`data_endpoint`）である。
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
- **書き**：最初のメッセージで、パス、モード、持ち主のユーザー（省くと exec と同じ Image の既定のユーザー。それもなければ root。2026-12-10 に root から替えた）、中身の大きさを渡し、続けて中身を流す。towa-guest-agent は同じディレクトリの一時ファイルに書き、fsync してから rename する。届いた大きさが宣言と違えば、置き換えずに一時ファイルを消す。
  大きさを宣言させるのは、流れの終わりだけでは、全部が届いたかを決められないためである。試験では、書きの途中でクライアントのタスクを止めると、ゲストにはふつうに終わった流れとして届き、届いたぶんだけでファイルを置き換えた。
- **stat**：大きさ、種類、モード、持ち主、更新の時刻。
- パスは絶対パスにする。towa-guest-agent は root として操作する（マシンの root への操作として、境界はマシンそのものである）。

## ポートの転送

データプレーンの `ConnectPort` は、マシンの中のループバックのポートへの TCP 接続を一本中継する（2026-12-12 に決定。[計画の未決事項](../plan.md#未決事項)だったもの）。
開発用のサーバーはマシンの中の `127.0.0.1` で待ち受けることが多いので、ホストからの DNAT ではなく、towa-guest-agent がマシンの中で `127.0.0.1:<port>` につなぐ。
DNAT では、ループバックだけで待ち受けるサーバーに届かず、ネットワークを持たないマシンにも届かないためである。

- **流れ**：TCP の接続一本に、gRPC の双方向の流れを一本使う。最初のメッセージ `open` でマシンとポート（1 から 65535）を渡し、続けて `data`（64 KiB まで）を送る。応答は、マシンの中でつながったときの `opened`、続けて `data` である。
- **宛先**：towa-guest-agent は `127.0.0.1` につなぎ、断られたら `[::1]` を試す（`localhost` に bind したサーバーが IPv6 だけで待ち受けることがあるため）。プロトコルにはアドレスの欄がなく、ループバックのほかにはつながない。マシンのネットワークから届く宛先への踏み台にさせないためである。
- **半分の close**：クライアントが書き終えたら `close_write` を送り、towa-guest-agent は接続の書く側だけを閉じて読み続ける。マシンの中の相手が書き終えたら（EOF）、応答に `eof` を送り、`close_write` が来るまでクライアントのデータを中継し続ける。両方の向きが終わると、流れはふつうに終わる。gRPC の送る側の終わりを `close_write` の代わりにしないのは、途中で止まったクライアントの流れがふつうの終わりとしてゲストに届くことがあるためである（ファイルの書きで確かめた件）。`close_write` なしに送る側が終わった流れは、クライアントが去ったものとして接続を捨てる。
- **誤り**：何も待ち受けていないポートは、流れの最初の応答の前に `CONNECTION_REFUSED` で断る。接続が途中で切られたら `CONNECTION_RESET` で終わる。マシンが止まれば、ほかの流れと同じく `GUEST_UNREACHABLE` で終わる。
- **背圧**：中継は gRPC のフロー制御に任せ、towa-node と towa-guest-agent は数個のメッセージしか溜めない。
- **トークン**：操作 `port` を許すトークンが要る。発行には scope `machines:port` か `machines:exec` が要り、どちらでもマシンの共有の一覧が効く（[マシンを操作できる人](sharing.md)）。`machines:port` は、ポートを転送できてもコマンドを動かせないトークンを作るためにある。例えば、上位層のプレビューの入口がこれを持てば、入口が破られてもマシンの中でコマンドは動かせない。`machines:exec` を持つ人は exec で中継を動かせるので、`machines:exec` は `machines:port` を含むものとして扱う（`machines:exec` のトークンから `machines:port` だけのトークンを作れる）。
- **互換**：towa-guest-agent は capability `port.connect` を、towa-node は `data.port` を申告する。`port.connect` を申告しない古いエージェントへの要求は、towa-node が待たずに `UNSUPPORTED` で断る。古い towa-node は `ConnectPort` を知らず、gRPC の `UNIMPLEMENTED` を返す。古い towa-node は知らない操作の文字列を無視するので、`port` を含むトークンでも exec とファイルは使える。
- **使われていないマシンの suspend**：開いている転送の接続は、使っていることとして数えない。`idle_suspend_secs` の時間は、ほかの流れと同じくトークンの発行（`connect`）から数え直すだけである。転送のあいだ止めたくなければ Lease を作る。
- **ブラウザへの公開**：HTTPS、サブドメインの分離、Cookie の扱いは持たない。上位層の責務とする。

## 同時の流れの上限

towa-node は、マシンごとに同時に開ける流れを 64 本までにする（[ランタイムの class](runtime-classes.md) で約束した件）。
超えたら `NO_CAPACITY` で断る。
ポートの転送の接続は別に数え、マシンごとに 64 本までにする。
ブラウザが開いたままにする接続で exec が締め出されず、その逆も起きないようにするためである。

## Lease

Lease は「このマシンを使っている」という期限つきの宣言である。

- `POST /v1/machines/{id}/leases`（期限の秒数と、表示用のメモ）、`GET /v1/machines/{id}/leases`（期限内のものの一覧）、`PUT /v1/leases/{id}`（延長）、`DELETE /v1/leases/{id}`（返す）。
  Machine の表示には入れない。Machine の一覧のたびに Lease を引くことになり、使う側（段階 1f）もまだないためである。
- 作る、延長する、返すには `machines:write` が、一覧には `machines:read` が要る。期限は 1 秒から 7 日まで。
- 期限は読むときに比べる。掃除のタスクは作らない。期限の過ぎた Lease は延長できず（`409`）、作り直す。
- 段階 1d には、Lease を使う側がない。使うのは、使われていないマシンを止める仕組み（段階 1f の suspend）である。
- 計画にある暗黙の Lease（接続中のセッションと実行中の exec）は、使う側ができる段階 1f で、ノードに問い合わせて数える。観測した状態に流れの数を入れると、exec のたびに状態が変わり、イベントが出続けるためである。

## CLI

CLI（`towa`）は、exec、シェル、ファイルの操作で、towa-api からトークンをもらってから、ノードのデータプレーンに直接つなぐ。
段階 1c の「API だけを呼ぶ」から変わる。

- `towa exec MACHINE [--tty] -- ARGV...`、`towa shell MACHINE`（端末を raw にして PTY セッションを開く）、`towa attach MACHINE EXEC_ID --offset N [--tty]`、`towa execs MACHINE [--running]`、`towa port-forward MACHINE [ADDR:]LOCAL:REMOTE...`、`towa file get|put|stat`、`towa lease create|list|renew|rm`。
- PTY セッションでは、Ctrl-] でセッションを動かしたまま抜ける。抜けたときと、接続が切れたときは、続きから読むための `towa attach` のコマンド（exec の ID と位置）と、`towa execs` のコマンドを表示する。
- `towa execs` は、マシンの exec の一覧（データプレーンの `ListExecs`。[プロトコル](protocols.md#マシンの中の操作はデータプレーンに分ける)）を、ほかの一覧と同じく `{"execs": [...]}` の JSON で出す。`--running` で動いているものだけにする。表示した ID と `stdout_end` を `towa attach MACHINE EXEC_ID --offset N` に渡せば、これから書かれる出力から読み直せる（`--offset 0` なら残っている出力をすべて）。
- 一覧を `towa exec list MACHINE` にしなかったのは、`towa exec` が最初の引数をマシンとして、残りをそのままコマンドとして受け取るためである。`towa exec list M` は、今も「マシン `list` で `M` を動かす」という意味になる。`towa exec --list` も、コマンドが要る `towa exec` に要らない場合を混ぜることになるので、`towa attach` と並ぶ別のコマンドにした。
- 終了コードは exec のものを返す（シグナルで終わったら 128 + 番号）。
- `towa port-forward` は、手元で待ち受け、受け付けた TCP の接続ごとに `ConnectPort` の流れを一本開く。`ADDR` を省くと `127.0.0.1` で待ち受け、`LOCAL` が 0 なら空いているポートを選ぶ。待ち受けたアドレスとマシンのポートを、標準出力に一行ずつの JSON で、標準エラー出力に文で出し、Ctrl-C まで続ける。対応はいくつでも並べられる。
- トークンは 60 秒で切れ、流れを開くときだけ確かめられるので、`towa port-forward` は一つのトークンを 40 秒使い回し、過ぎたら、またはノードに断られたら取り直す。接続のたびには取らない（取るたびに `machine.connect` のイベントが出るため）。
- 一本の接続の失敗（何も待ち受けていないポート、トークンの取り直しの失敗など）は標準エラー出力に出して、その接続を閉じるだけで、待ち受けは続ける。ノードが `ConnectPort` を知らないとき（`UNIMPLEMENTED`）と、マシンのエージェントが `port.connect` を申告していないとき（`UNSUPPORTED`）は、後の接続も通らないので、理由を出して終わる。

## 段階 1d でやらないこと

- ノードのプロトコルの mTLS と、ホストをまたぐデータプレーンの接続（TLS の証明書、宛先の解決）。どちらも、ノードが複数になる段階 4 で作る。段階 1d のデータプレーンは、towa-node と同じホストからつなぐ。
- ブラウザから直接つなぐ形（gRPC-Web や WebSocket）。上位層が中継する。
