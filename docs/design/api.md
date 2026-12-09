# towa-api の設計（段階 1c）

段階 1c で作る towa-api の骨格の形を決める。
対象は、Principal とトークン、Project、Image、Template、Machine の望む状態、冪等キーつきの Operation、制御ループ、Event、最小の CLI である（[計画](../plan.md#1ctowa-api-の骨格)）。
PTY、データプレーンのトークン、Lease は段階 1d、egress は段階 1e で足す。

2026-12-09 に次を決めた。

- 公開の API は HTTP と JSON にする。イベントの流れは SSE で配る。ノードのプロトコルは gRPC のままである。
- DB は SQLite と PostgreSQL の両方を扱う。
- トークンは不透明な文字列にし、DB に持つ。

## 部品とクレート

- `towa-api`：制御プレーンのデーモン（axum）。設定ファイルは起動に要るもの（待ち受け、DB の URL）だけを持つ。ノードの宛先など振る舞いを決めるものは API の資源にする（[教訓 15](../lessons-from-chloe.md#15-設定の置き場所が四つある)）。
- `towa`：最小の CLI。API だけを呼ぶ。

## DB

sqlx の `Any` ドライバーで、同じ問い合わせを SQLite と PostgreSQL の両方に投げる。
両方で同じ意味になるように、次を守る。

- 値の型は、整数（`BIGINT`）、文字列（`TEXT`）、真偽値、バイト列だけにする。ID は文字列、時刻は UNIX 時間のミリ秒、構造のある値は JSON の文字列にする。
- 引数は `$1` の形で書く（両方が受け付ける）。
- 違いはスキーマの定義だけに閉じ込め、移行は版ごとに二つの方言を並べる。
- 同時に書く者どうしの競合は、行の `generation` などを条件にした `UPDATE ... WHERE` で判定する。`SELECT ... FOR UPDATE` は使わない（SQLite にない）。
- イベントの連番は、カウンターの行を更新して取る。PostgreSQL の連番の型は、コミットの順と番号の順がずれ、カーソルで読む者が飛ばしてしまうためである。カウンターの行は書き込みを一列に並べるので、番号の順にコミットされる。

試験は、どちらの DB でも同じものを既定で回す。PostgreSQL は、手元の Docker で立てる使い捨てのコンテナを使う。

## 資源

資源はすべて不透明な ID（`prj_…`、`mch_…` のように種類の接頭辞を付ける）を主キーにし、名前は別名として持つ。

| 資源 | 段階 1c で持つもの |
| --- | --- |
| Principal | ID、名前、種類（人、サービス、AI。表示用で、権限を決めない）、運用者かどうか、無効かどうか |
| Token | ID、秘密のハッシュ、権限の元の Principal、持ち主の Principal、スコープ、Project の絞り込み、期限、親のトークン、取り消し |
| Project | ID、名前、メンバー（Principal と役割） |
| Image | ID、Project、名前、取り込み元（OCI の参照）、digest、大きさ、既定のユーザー、状態 |
| Template | ID、Project、名前、Image、runtime class、既定の資源 |
| Machine | ID、Project、名前、Template から写した Image と runtime class と資源、ノード、望む状態、世代、観測した状態（キャッシュ） |
| Operation | ID、Project、種類、引数、冪等キー、状態、結果、誤り |
| Node | ID、宛先、データプレーンの宛先、最初の `Hello` で記録した `node_id`、申告した能力と容量（運用者だけが書く） |
| Registry | Image の取り込み元として許す registry のホスト名（運用者だけが書く） |
| Event | 連番、時刻、Project、種類、対象、内容、権限の元、持ち主、トークンの ID |

Machine は作成のときに Template の値を写し取り、あとで Template が変わっても追従しない。
段階 1c で作成のあとに変えられるのは `desired_state` だけである（ノードは Image、runtime class、ディスクの大きさの変更を断る）。

作成のときに、API で次を断る。

- READY でない Image、ノードが申告していない runtime class、ノードの容量を超える資源。
- 許可リストにない registry からの Image の取り込み。リストの既定は空で、すべて断る。取り込み元を指定できる者は、ノードに任意の URL へ GET させられるためである（[プロトコル](protocols.md)）。
- Template か、消し終えていない Machine が参照している Image の削除。
egress の Principal（[ADR 5](../adr/0005-principal-egress.md)）は、作成に使ったトークンの権限の元として記録だけしておき、使うのは段階 1e からである。

## 認証と権限

### トークン

トークンは `towa_<ID>_<秘密>` の形の文字列で、DB には秘密の SHA-256 だけを置く。ID と秘密は英数字だけにする（`_` を含めると切れなくなる）。
要求は `Authorization: Bearer` で送る。

トークンは二人の Principal を持つ。

- **権限の元**：このトークンで行えることの上限を決める Principal。
- **持ち主**：このトークンを持って呼んでくる Principal。監査に残す。

ふつうのトークンでは二つは同じである。
委任のトークンでは、権限の元が利用者、持ち主が上位層のサービスになる。

トークンから新しいトークンを作るときは、範囲を狭めることしかできない。

- スコープは親の部分集合、期限は親以前、Project の絞り込みは親の部分集合にする。
- 持ち主を別の Principal に替えられる（委任）。権限の元は替えられない。
- マシンでの絞り込みは、段階 1d（データプレーンのトークン）で足す。
- 親を取り消すと、子もすべて使えなくなる（使うたびに親をたどって確かめる）。

### 権限の判定

要求が許されるのは、次のすべてを満たすときである。

1. トークンが有効である（期限、取り消し、親の連鎖、二人の Principal が無効でない）。
2. 操作に要るスコープをトークンが持つ。
3. 対象の Project をトークンが絞り込みで外していない。
4. 権限の元の Principal が、その Project で要る役割を持つ（運用者は全 Project）。

スコープと役割は次のとおりである。

| スコープ | 行えること | 要る役割 |
| --- | --- | --- |
| `machines:read` | Machine、Image、Template、Operation、Event を読む | viewer |
| `machines:write` | Machine の作成、望む状態の変更、削除 | member |
| `images:write` | Image の取り込みと削除、Template の作成と削除 | member |
| `projects:admin` | Project のメンバーの変更 | admin |
| `tokens:write` | 自分のトークンから狭めたトークンを作る、取り消す | （役割は問わない） |
| `operator` | Node、Principal、Project の作成 | 運用者 |

最初の運用者とそのトークンは、`towa-api bootstrap` で DB に直接作る。

## 冪等キー

資源を作る要求と操作の要求は、`Idempotency-Key` のヘッダーを必須にする。
キーは、権限の元の Principal ごとに一意で、同じキーで送り直すと、最初の結果をそのまま返す。
同じキーで中身の違う要求が来たら、`409` で断る（要求の本文のハッシュを一緒に持つ）。
キーの同一性には、メソッドとパスも含める。
キーの記録と資源の作成は、一つのトランザクションで書く。
キーの記録は 24 時間で捨てる。

## Machine の望む状態

[ADR 3](../adr/0003-state-and-operations.md) のとおり、Machine は `desired_state`（`running`、`stopped`、`deleted`。`suspended` は段階 1f）と `generation` を持つ。

- 変更は `generation` を一つ上げる。
- 要求は、呼び出し元が見た `generation` を条件にできる（`If-Match`）。
- 観測した状態（ノードの phase、`observed_generation`、誤り）は、制御ループが書くキャッシュであり、判断は毎回ノードの最新の報告で行う。

`deleted` にしたマシンは、ノードで消え終えたら制御ループが `ForgetMachine` を送り、API の上でも消し終えた印を付ける。

## Operation

段階 1c の操作は、Image の取り込みと削除である。
Machine の作成は操作にせず、冪等キーつきの資源の作成にする。
操作の ID は towa-api が決め、ノードの `StartOperation` にも同じ ID を使う（送り直しても二重にならない）。
段階 1c の操作は取り消せない（ノードのプロトコルに取り消しがまだない）。

## 制御ループ

制御ループは towa-api の中で、ノードごとに一本動く。
プロセスのメモリには何も頼らず、毎回 DB とノードの報告だけから次の手を決める。
ノードを呼ぶのは制御ループだけで、API のハンドラーは DB だけを書く。

1. ノードに接続し、`Hello`、`GetState`、`Watch` の順に呼ぶ。`Hello` の `node_id` が記録と違えば何も送らず、誤りをイベントにする（宛先の書き間違いで、別のノードに全マシンを作りに行かないため）。
2. DB の Machine を、ノードの宣言（`MachineSpec`）に写して `PutMachine` で送る。ノードが受け付けた世代が DB の世代と同じなら送らない。
3. ノードの報告が変わったら、観測した状態を DB に書き、変化をイベントにする。
4. DB の Image の取り込みと削除のうち、ノードで終わっていないものを `StartOperation` で送る。
5. 一定の間隔で、`Watch` が来なくても 2 と 4 をやり直す。

ノードが永続の誤り（送り直しても直らないもの）を返したら、Machine の状態とイベントに出し、送り直しを繰り返さない。
DB にないマシンがノードにいても、消さずにイベントにする（引き取るだけで、殺して合わせない）。

段階 1c ではノードは一台で、Machine は作成のときにそのノードに置く。
配置は段階 4 で作る。

## Event

イベントは、DB に書いた連番つきの記録である。

- 読むのは `GET /v1/events?after=<連番>`（一覧）と `GET /v1/events/stream`（SSE。`Last-Event-ID` か `after` で続きから）。
- 読めるのは、トークンで読める Project のイベントだけである。
- 要求から生じたイベントには、権限の元、持ち主、トークンの ID を記録する。監査ログはイベントの写しにする（[計画](../plan.md#中核の概念)）。
- 新しいイベントは、同じプロセスの中では通知で、別のプロセスに対しては短い間隔の読み直しで届ける（PostgreSQL の `LISTEN` は後で足せる）。

## HTTP の形

- 資源は `/v1/` の下に置く。Project に属する資源は `/v1/projects/{project}/machines` のように Project の下に置き、ID での取得は `/v1/machines/{id}` のように短い形も持つ。
- 誤りは `{"error": {"kind": "...", "message": "...", ...}}` の形にし、`kind` はノードのプロトコルの誤りの種類に合わせた機械が読める名前にする。
- 一覧はカーソルでページを分ける。

## 試験

- `crates/towa-api/tests`：SQLite と PostgreSQL（`scripts/pg.sh up` で立てる使い捨てのコンテナ）の両方で、同じ試験を回す。相手の towa-node は、本物のライブラリと偽のランタイムで、同じプロセスの中に立てる。towa-api と towa-node は、それぞれ自分の tokio のランタイムで動かし、落とすときはランタイムごと捨てる（プロセスが死んだときと同じく、接続も消える）。
- `scripts/e2e-test.sh [postgres]`：段階 1c の完了条件。sagit で本物の towa-api、towa-node、CLI を動かし、Firecracker と gVisor のマシンが、towa-api と towa-node をそれぞれ（と両方を同時に）SIGKILL しても同じ pid のまま動き続け、宣言した状態に収束することを確かめる。
