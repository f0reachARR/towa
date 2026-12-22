# towa-api の設計（段階 1c）

段階 1c で作る towa-api の骨格の形を決める。
対象は、Principal とトークン、Project、Image、Template、Machine の望む状態、冪等キーつきの Operation、制御ループ、Event、最小の CLI である（[計画](../plan.md#1ctowa-api-の骨格)）。
PTY、データプレーンのトークン、Lease は段階 1d（[マシンの中の操作](machine-ops.md)）、egress は段階 1e で足す。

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
- イベントは、トランザクションのほかの書き込みをすべて終えてから書く。カウンターの行のロックを最後に取ることで、二つのトランザクションが互いの待つ行を持ち合わない。
- SQLite は先行書き込みログ（`journal_mode = WAL`）で開く。towa-broker が別のプロセスとして読むので、towa-api の書き込みと待ち合わせないためである。コミットごとにディスクを待つ（`synchronous = FULL`）のは変えない。
- 移行は、PostgreSQL では advisory lock の下で行う。towa-api が同時に二つ起動しても、片方が移行し、もう片方はそれを待ってから、何もしないで済む。
- 部分インデックスは、問い合わせがその条件をそのまま書く（リテラルのフラグか `IS NOT NULL`）ときだけ作る。SQLite は、束縛した値からは部分インデックスの条件を導かないためである。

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
| Machine | ID、Project、名前、ホスト名、Template から写した Image と runtime class と資源、ノード、望む状態、世代、観測した状態（キャッシュ） |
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
  運用者のトークン（Project に絞っていないもの）は、どの Principal でも持ち主にできる。
  それ以外のトークンが持ち主にできるのは、有効な、種類が `service` の Principal だけである（利用者から service への委任。種類が `agent` の Principal は含まない）。
  service の同意は求めない。そのため、利用者は service を持ち主とするトークンを作り、自分で使えば、イベントや Lease にその service を持ち主として残せる。権限の元は利用者のままで、権限は広がらない。2026-12-21 に、この食い違いを受け入れて、e2e 2b の委任を残すと決めた。
  持ち主はイベントに残るので、誰でも人を持ち主にできると、他人の同意なしにその人を持ち主として記録できてしまう（2026-12-17 のレビュー、S28）。
  運用者でないトークンが `service` 以外の Principal を指定すると、その Principal があるかどうかにかかわらず `403` で断る。
- マシンでの絞り込みは、API のトークンには持たせない。マシンごとの権限は、データプレーンのトークン（段階 1d、[マシンの中の操作](machine-ops.md#データプレーンのトークン)）が担う。例外は、マシンの中から使うマシンのトークンで、自分の子孫にだけ届く（段階 2c、[ADR 6](../adr/0006-machine-authority-and-broker.md)）。
- 親を取り消すと、子もすべて使えなくなる（使うたびに親をたどって確かめる）。

### 権限の判定

要求が許されるのは、次のすべてを満たすときである。

1. トークンが有効である（期限、取り消し、親の連鎖、二人の Principal が無効でない）。
2. 操作に要るスコープをトークンが持つ。
3. 対象の Project をトークンが絞り込みで外していない。
4. 権限の元の Principal が、その Project で要る役割を持つ（運用者は全 Project。Project に絞った運用者のトークンは、絞った先で member 以上。後述）。

スコープと役割は次のとおりである。

| スコープ | 行えること | 要る役割 |
| --- | --- | --- |
| `machines:read` | Machine、Image、Template、Operation、Event を読む | viewer |
| `machines:write` | Machine の作成、望む状態の変更、削除。Lease。共有の一覧の変更（段階 2f）。egress の欄では、Project が許す範囲の外を選ぶのに `egress:grant` も要る | member |
| `machines:exec` | データプレーンのトークンの発行（exec、PTY セッション、ファイル、ポートの転送） | member |
| `machines:port` | データプレーンのトークンの発行（ポートの転送だけ）。`machines:exec` はこれを含む | member |
| `images:write` | Image の取り込みと削除、Template の作成と削除 | member |
| `projects:admin` | Project のメンバーの変更。Project の egress の選択肢（既定の profile、メンバーが選べる profile と ruleset の一覧。[egress](egress.md#api-の資源)）の変更 | admin |
| `tokens:write` | 自分のトークンから狭めたトークンを作る、取り消す | （役割は問わない） |
| `credentials:read` | 自分の Credential を読む、一覧する。`credentials:write` はこれを含む | （役割は問わない） |
| `credentials:write` | 自分の Credential を取り消す（段階 1e）。自分の値を送って、自分の Credential を登録する（段階 2a）。マシンの外でのログインを始める（段階 2g。Project で共有するには、その Project の `projects:admin` も要る） | （役割は問わない） |
| `egress:grant` | マシンへの期限つきの許可の作成と取り消し（段階 1e）。Project が許す範囲の外の profile と ruleset をマシンに選ぶ | admin |
| `operator` | Node、Principal、Project の作成。egress の資源（secret source、ruleset、profile）の変更と、Credential の登録（段階 1e）。OAuth App の変更（段階 2g） | 運用者 |

`machines:port` は、ポートを転送できてもコマンドを動かせないトークンのためにある（上位層のプレビューの入口などが持つ。[ポートの転送](machine-ops.md#ポートの転送)）。
exec を許された人は exec で中継を動かせるので、`machines:exec` を持つトークンは `machines:port` も持つものとして扱い、そこから `machines:port` だけのトークンを作れる。
`machines:port` だけのトークンでは、`exec` と `files` のデータプレーンのトークンも、ほかの `machines:exec` の呼び出しも断る。

段階 2f から、Machine を操作するスコープ（`machines:write`、`machines:exec`、`machines:port`、commit の `images:write`）は、役割に加えて、マシンの共有の一覧に入っていることも求める（[マシンを操作できる人](sharing.md)）。

段階 1e より前に作ったトークンは、作ったときの全スコープしか持たないので、`credentials:write` と `egress:grant` を持たない。
`credentials:read` は、取り消しや登録をさせずに自分の Credential を見せるトークンのためにある。`credentials:write` を持つトークンは `credentials:read` も持つものとして扱い、そこから `credentials:read` だけのトークンを作れる。
スコープ、エラーの種類、イベントの種類は、コードでは列挙型で定義している（`towa-api` の `auth::Scope`、`error::Kind`、`events::EventKind`）。egress の資源と API は [egress](egress.md#api-の資源) に書いた。

最初の運用者とそのトークンは、`towa-api bootstrap` で DB に直接作る。

運用者として振る舞えるのは、`operator` のスコープを持ち、Project に絞っていない運用者のトークンだけである。
Project に絞った運用者のトークンは運用者ではなく、`operator` のスコープを持てば、絞った先の各 Project のメンバー（member）として振る舞う。`operator` のスコープを持たなければ、運用者でない Principal のトークンと同じく、`members` の役割だけを持つ。
運用者がその Project の `members` に入っていなくても member の役割を持ち、`members` で admin なら admin になる。
Project、Node、Principal の作成、egress の資源の変更、他人のトークンの取り消しなど、運用者の操作はできない。
絞ったトークンが運用者のままだと、Project の作成のような、どの Project にも属さない操作が絞り込みに関係なくできてしまう。
そこで、絞ったトークンは、絞った先で働く利用者のトークンと同じに扱う（2026-12-17 のレビュー、S24）。
`GET /v1/whoami` の `operator` は、そのトークンが運用者として振る舞うかを返す。

Principal を作れるのは、さらに期限もない運用者のトークンだけである。
新しい Principal のトークンには親も期限もなく、全スコープを持ち、作ったトークンを取り消しても残るので、期限つきのトークンから作れると、期限を抜けられてしまう。
トークンが届かない Project は、存在しない Project と同じ `404` で答える。

## 冪等キー

資源を作る要求と操作の要求は、`Idempotency-Key` のヘッダーを必須にする。
キーは、トークンごとに一意で、同じキーで送り直すと、最初の結果をそのまま返す。権限の元が同じでも、別のトークン（委任のトークン、狭めたトークン）の答えは受け取らない。トークンを作り直して送り直すと、新しい要求として扱う。
同じキーで中身の違う要求が来たら、`409` で断る（要求の本文のハッシュを一緒に持つ）。
キーの同一性には、メソッドとパスも含める。
キーの記録と資源の作成は、一つのトランザクションで書く。
キーの記録は 24 時間で捨てる（一時間ごとに掃除する）。

Principal とトークンの作成は、冪等キーの対象にしない。
キーの記録は応答をそのまま持つので、そこに一度だけ見せるトークンの秘密が残ってしまう。
送り直して二つできたトークンは、使わないほうを取り消せば済む。

## Machine の望む状態

[ADR 3](../adr/0003-state-and-operations.md) のとおり、Machine は `desired_state`（`running`、`stopped`、`suspended`、`deleted`）と `generation` を持つ。

- 変更は `generation` を一つ上げる。
- 要求は、呼び出し元が見た `generation` を条件にできる（`If-Match`）。
- 観測した状態（ノードの phase、`observed_generation`、誤り）は、制御ループが書くキャッシュであり、判断は毎回ノードの最新の報告で行う。
- 宣言の誤り（`declaration_error`）は、観測した誤りとは別の欄に置く。宣言がノードに届かない一時的な誤り（送り直す）と、ノードが断った永続の誤り（送り直さない）がここに入り、次に宣言が受け付けられたら消す。同じ欄にすると、ノードの報告と宣言の誤りが交互に書き換わり、そのたびにイベントが出てしまう。
  二つは `declaration_rejected` で見分ける（2026-12-17）。真なら、最新の宣言をノードが断っていて、新しく宣言するまでマシンはその状態にならない。待つ側（towa-mcp の `wait_secs`）が、送り直されない宣言を待ち続けないためである。

`deleted` にしたマシンは、ノードで消え終えたら制御ループが `ForgetMachine` を送り、API の上でも消し終えた印を付ける。
`deleted` にしたマシンと消し終えたマシンは、もう何も変えられない。`PATCH` は何も変えずに `409`（`FAILED_PRECONDITION`）で断り、`DELETE` をもう一度送ると、何も変えずに今のマシンを返す。
変更は、マシンの行を押さえてから、共有の一覧を読み直して判断する（[マシンを操作できる人](sharing.md)）。最初の確認のあとで一覧が変わっていれば、変わった一覧で断る。`connect`、Lease の作成、commit も同じである。

### ホスト名

マシンのホスト名は、作るときに名前から（名前がなければ ID から）決め、Machine の `hostname` に置く。`a-z`、`0-9`、`-` 以外は `-` にし（ID の `_` など）、両端の `-` を除き、63 文字で切る（`towa_node_proto::hostname_from`）。名前は作ったあとで変えられないので、ホスト名も変わらない。

- **起動のたびに効く**：ノードは、マシンを起動するたびにゲストへホスト名を渡す。ゲストは、カーネルのホスト名、`/etc/hostname`、`/etc/hosts` の行を書く（[プロトコル](protocols.md)）。
- **`null` のマシン**：この変更より前に作ったマシンと、capability `machine.hostname` を申告しないノードで作ったマシンは、`hostname` が `null` で、ノードが ID から作った名前になる。あとから名前で決め直すことはしない。ノードは宣言を世代ごとに記録しているので、同じ世代の宣言にホスト名を足すと、違う宣言として断られるためである。
- **重なり**：ホスト名は重ならないとは限らない。名前は Project の中でだけ重ならないので、別の Project には同じホスト名のマシンがありうる。同じ Project でも、末尾の `-` を除くので、`a` と `a-` は同じホスト名になる。
- **ノードが古い版に戻ったとき**：ホスト名を決めたマシンの宣言は、ノードが capability `machine.hostname` を申告しなくなったあいだ送らず、`declaration_error`（`UNSUPPORTED`）にする。

### suspend（段階 1f）

- `suspended` は、ノードの runtime class が capability `suspend` を申告しているときだけ受け付ける（ほかは `409`、`UNSUPPORTED`）。作るときの `desired_state` には使えない。
- `running` に戻すと、ノードが suspend のイメージから戻す。suspended のマシンへの `connect` は `409` で断る。つなぐことで戻すのではなく、望む状態を変えて戻す（計画の「明示の遷移」）。
- `restore_policy`（`require` か `cold_boot`。既定は `require`）は、イメージを戻せないとき（runtime の版が変わったなど）の扱いである。ノードの宣言の一部なので、変えると `generation` が上がる。`require` では復元に失敗して（`RESTORE_INCOMPATIBLE`）イメージを残し、`cold_boot` ではイメージを捨ててディスクから起動し直し、`machine.cold_booted` を出す。黙ってコールドブートすると、保つと約束したプロセスを失うためである（計画の「指紋と復元の方針」）。
- ノードが報告する最後の復元の結果は `last_restore` に置き、変わるたびに `machine.restored` か `machine.cold_booted` を出す。
- `idle_suspend_secs`（60 秒から 30 日。`null` で切る）を持つマシンは、動いていて、Lease も実行中の exec（暗黙の Lease。[マシンの中の操作](machine-ops.md#lease)）もなく、最後に動き始めたとき、`connect` したとき、Lease を外したとき、最後の Lease が切れたとき、最後の exec が終わったときのうち遅いものから、その時間が経つと suspend される（`machine.auto_suspended`）。既定では切ってある。towa-api だけが持つ値なので、変えても `generation` は上がらない。制御ループは、選んだときと同じ条件を付けた一つの UPDATE で望む状態を変えるので、その間に Lease が作られたり、望む状態が変わったりすれば、そちらが勝つ。

### commit とタグ（段階 1g）

- `POST /v1/machines/{id}/commit`（`{"name"?, "tag"?, "user"?}`。`user` は「Image の既定のユーザー」の節）は、stopped のマシン（望む状態が `stopped` で、ノードがその世代で stopped と報告している）のディスクから Image を作る。ほかは `409`。トークンには `images:write` と、マシンの中身を読むことになるので `machines:exec` の両方が要る。
- commit が終わるまで（Image が `ready` か `failed` になるまで）、そのマシンの望む状態と `restore_policy` は変えられない（`409`）。ただし削除は除く（次の項）。commit を受けた UPDATE が `machines.committing` を数え、望む状態を変える UPDATE が同じ行の `committing = 0` を条件にするので、PostgreSQL の READ COMMITTED でもどちらかが先に決まる。ノードの側でも、commit の操作が終わるまで、そのマシンを起動も削除もしない。
- **commit の途中の削除**（2026-12-17 に追加）：削除（`DELETE`、`PATCH` の `desired_state: deleted`、親と一緒の削除）だけは、commit の途中でも受け付ける。望む状態を変える UPDATE の条件は `committing = 0 OR 望む状態が deleted` である。消えたいマシンが commit のせいで残り続け、トークンを失ったまま資源を持ち続けないためである。
  - ノードは、削除の宣言を受けても、commit の操作が終わるまでマシンのディスクに触らない（`Committing` の条件で待つ。towa-node が再起動しても、終わっていない commit の操作から同じように待つ）。スナップショットを取っている途中でディスクを消すことはない。
  - commit がノードで終われば Image は `ready` になり、タグも付け替える。Image は thin のスナップショットで、元のマシンのボリュームを消しても壊れない（[ADR 4](../adr/0004-images.md) の結果）ので、使える Image として残す。失敗すれば `failed` である。
  - 削除の宣言が commit の操作より先にノードに届くと（制御ループは、マシンの宣言を操作より先に送る）、ノードは commit を `MACHINE_NOT_STOPPED`（消した後なら `MACHINE_NOT_FOUND`）で断り、Image は `failed` になる。どちらの道でも Image は `importing` のまま残らず、`committing` も戻る。
  - これは、[ADR 3](../adr/0003-state-and-operations.md) の競合の規則「削除は実行中の操作を取り消す」から意図して外れる決定である（2026-12-17 に決定）。commit は取り消さず、ノードが終わらせてから削除する。ノードのプロトコルの v1 に操作の取り消しがなく、commit は CoW のスナップショットで短い時間で終わるためである。
- Image は、親の Image（`parent`）、元のマシン（`source_machine`）、作った Principal（`created_by`）、ゲストがブロックを書いたか（`guest_written`）を持つ。`guest_written` の Image は、capability `disk.guest_blocks` を申告しない runtime class の Template とマシンには使えない（`400`、`UNSUPPORTED`。[ADR 4](../adr/0004-images.md)）。
- タグは Project の中の名前で、`PUT /v1/projects/{p}/image-tags/{tag}`（`{"image"}`、`ready` の Image だけ）で付け替え、`DELETE` で外す。commit の `tag` は、Image が `ready` になったときに付け替える。
- Template は `image` の代わりに `image_tag` を持てる。マシンを作るたびに、その時点でタグが指す Image を写し取る。タグがなくなっていれば `409`（`IMAGE_NOT_FOUND`）。
- Image の削除は、タグが指しているあいだ、タグに従わない Template が参照しているあいだ、消し終えていないマシンが使っているあいだは断る。タグに従う Template は、作ったときの Image を引き止めない。
- イベント：`image.committing`、`image.tagged`、`image.untagged`。commit の完了は取り込みと同じ `image.ready` か `image.failed` である。

### マシンが作るマシン（段階 2c）

[ADR 6](../adr/0006-machine-authority-and-broker.md) のとおり、マシンは自分のトークンで、方針の範囲のマシンを作れる。

- **方針**：マシンの作成の本文の `spawn` に、`classes`（必須）、`templates`（ID か名前。省くと Project のどれでも）、`max_children`（1 から 64）、`depth`（1 から 4。既定 1 で、子はマシンを作れない）、`max_vcpus`、`max_memory_bytes`、`max_disk_bytes` を書く。方針を書くには、`machines:exec` も要る。方針はマシンの `spawn` に残り、後から変えられない。
- **トークン**：方針を持つマシンには、towa-api がマシンの Principal（種類 `machine`、名前 `machine-<マシンの ID>`、`machine` にマシンを記録）とトークンを作る。権限の元はマシンの egress の Principal、持ち主はマシンの Principal で、上位層のサービスの委任のトークンと同じ形になる。イベントの持ち主の欄に、マシンの Principal がそのまま出る。マシンの Principal は、ほかのトークンの持ち主にも Project のメンバーにもなれず、手で作ることもできない。スコープは `machines:read`、`machines:write`、`machines:exec`（作る呼び出し元のトークンが三つとも持っていなければ断る）、Project はマシンの Project だけである。トークンはマシンの寿命に結びつき、期限も親もない（マシンを作ったトークンが先に切れても、マシンのトークンは残る）。マシンの削除を求めた時点と、トークンを運ぶ Credential を取り消した時点で、マシンの Principal を無効にし、トークンを取り消す。どちらも、そのマシンの子孫のトークンを同じトランザクションで止める（子孫は、そのマシンのトークンで作られたため）。子孫の削除が後で失敗しても、トークンは止まったままである。マシンの削除は、最初に egress の版の行を押さえ、組み立てる egress の設定が変わるときだけ版を上げる（2026-12-17 に変更）。変わるのは、消すマシンのトークンを運ぶ Credential が取り消されていないときと、無効にする Principal（消すマシンと子孫のマシンの Principal のうち、まだ無効でないもの）が取り消されていない Credential を持つときである。egress を持つマシン自身は、削除を求めた時点では組み立てから外れない。ノードが手放して towa-api が忘れた時点で外れ、そのとき版を上げる。版の行を判定より先に押さえるので、同時に Principal の Credential を作ったり結びつけたりする書き込み（同じ行を押さえる）は、判定に入るか、削除のあとに続くかのどちらかになる。木の削除はマシンごとに別のトランザクションで進むので、いつも上げると、木のマシンの数だけ egress のノードすべてに同じ設定を送り直すことになる。トークンに親がないので、利用者が `/v1/tokens/{id}` で取り消すことはできない（運用者はできる）。止めるには、マシンを消すか Credential を取り消す。egress の Principal が運用者でも、マシンのトークンは運用者として振る舞わない（Project の役割の判定だけは運用者として数える）。
- **届け方**：トークンは towa-broker の値（`credentials.machine` にマシンを記録した Credential）にし、towa-api の設定の `[broker]` の `machine_token_slot`（`towa.token` など）の slot に結びつける。その slot の ruleset がマシンの profile か追加の ruleset になければ、作成を断る。この Credential は、ほかのマシンには結びつけられず、towa-broker もほかのマシンには答えない。方針を持つマシンは `network = egress` でなければならない。
- **届く範囲**：マシンのトークンで呼べる経路を、Template と Image を読むこと、マシンの一覧と作成、マシンを読む、変える、消す、入る（`connect`）、egress を読むこと、イベントを読むこと（一覧とストリーム）に限る。ほかの経路は `403` で断る。マシンを引く経路では、自分が作ったマシンとその子孫に限り（自分自身は読むだけ）、ほかのマシンは無いものとして `404` で答える。一覧も、自分の子孫だけを返す。イベントは、自分と子孫（孫以下を含む）を対象とするものだけを返す。ストリームでは、開いた後に作られた子孫も、その `machine.created` から加える。イベントには、子孫を操作した人の Principal とトークンの ID も、ほかの呼び出し元と同じく載る。
- **子の検査**：子の Project と egress の Principal は親と同じになる。Template のランタイムクラスと Template が方針の中にあり、生きている子の数が `max_children` 未満で、大きさが方針の上限以下であることを確かめる。egress は、profile が親と同じ（省くと親のものを入れる）、追加の ruleset が親の持つものの中から、Credential が親に結びついているものの中から（親のトークンは除く）でなければならない。親が `network = none` なら、子も `none` に限る。子に方針を書くときは、親の方針の中に収まり（`depth` は親より小さい）なければならない。
- **同時の要求**：子を作るトランザクションは、egress の版を上げたあと、最初に親の行を更新して押さえ、方針と egress を読み直す。親の削除と、同時に作る子は、この行で順番を待つので、親より長く残る子はできず、`max_children` も超えない。
- **冪等キー**：マシンのトークンのキーは、egress の Principal（権限の元が同じ）のキーとも、ほかのマシンのキーとも分けて覚える（マシンごと）。同じキーで、別の呼び出し元の答えを受け取ることはない。
- **寿命**：子は `parent` に親を記録する。親の削除を求めると（`DELETE` でも、`PATCH` の `desired_state: deleted` でも）、子とその子孫の削除も求める（親を消した呼び出し元の権限で。一つずつ求めるので、その間に別の変更があった子は残り、ログに出す。commit の途中の子も消す）。この削除は親の削除を書いた後の別の書き込みなので、途中で止まることがある。それを拾うため、制御ループが一定の間隔（`resync`）で、先祖のどれかが削除を求められた（または忘れられた）のに自分は求められていないマシンを探し、API の削除と同じ条件（読んだ世代。commit の途中でもよい）で削除を求める（子孫のマシンのトークンは、親の削除と同じトランザクションですでに取り消してある）。イベントは `machine.desired` で、`data.with_ancestor` に削除された先祖の ID が載り、呼び出し元は空である。世代が変わっていた子は、次の回にまた試す。親の停止と suspend は子に影響しない。
- **試験**：`crates/towa-api/tests/spawn.rs` と、sagit の `scripts/e2e/2c.sh`（`TOWA_E2E=2c`）。e2e では、gVisor の親の中から curl で towa-mcp を呼び（kanata がトークンを入れる）、別の Template から Firecracker の子を作って exec し、親を suspend しているあいだも子の exec が続き、親を消すと子も消えることを確かめる。

#### 段階 2c で作っていないもの

- マシンのトークンでの Lease の作成。今は `403` で断る。
- 子のマシンの中から、ノードのデータプレーンに直接つなぐこと。データプレーンの宛先はホストの中の名前なので、ゲストからは届かない。今は、親の中のエージェントは towa-mcp の exec を使う。ポートの転送には、ゲストから届く宛先（kanata を通す名前）が要る。
- 子の削除が一部だけ失敗したときに、後から消し直すこと。消えなかった子のトークンは、親の削除と同時に止まっている。
- 名前が重なったときの `409` は、マシンのトークンにも、届かないマシンの名前があることを教えてしまう。
- マシンのトークンでの一覧は、マシンごとに親をたどるので、マシンが多いと遅い。

### マシンを操作できる人（段階 2f）

[マシンを操作できる人](sharing.md) のとおり、マシンの木は共有の一覧（`shared_with`）を一つ持つ。

- **一覧の置き場所**：一覧を持つのは根のマシンだけだが、木のどの行の `machines.shared_with` にも根の一覧の写しを置く。子は作るときに根の一覧を写し、根の一覧を変えるトランザクションは木の行をすべて書き換える。権限の確かめ、egress の組み立て、towa-broker は、マシンの行だけを読めばよい。マシンの応答の `shared_with` も、この欄をそのまま返す。
- **確かめる場所**：マシンを引く経路（`images::owned`）で、`machines:read` と `egress:grant` 以外のスコープのときに一覧を確かめる。入っていない呼び出し元には、そのマシンを読める（Project で `machines:read` を持つ）なら `403`、読めなければ `404` で答える。`DELETE /v1/machines/{id}` だけは、Project の admin（`projects:admin`）なら一覧に関係なく通す。親と一緒に消える子孫にも、同じ例外が効く。
- **一覧の変更**：`PUT /v1/machines/{id}/shared-with`（`{"shared_with": [...]}`）。権限の元が egress の Principal であるトークンか、運用者に限る（ほかは `403`）。マシンのトークンの経路には入れていない。子のマシンは `400`、空でない一覧を空にする変更は `409`。応答はマシンで、木のマシンごとに `machine.shared_with_changed`（`shared_with`、egress の版、根の ID）を出す。同じ一覧なら何も変えず、イベントも出さない。
- **同時の要求**：一覧の変更、egress の欄の変更、子の作成は、どれも egress の版を上げたあと、根の行を更新して押さえ、それから一覧と結びつけを読む。一覧を足す変更と、木のどこかへの個人の Credential の結びつけは、この順番を待つので、両方が通ることはない。組み立ては一覧に従う（共有の木の個人の Credential は配らない）ので、一覧の変更も egress の版を上げる。
- **`409` の中身**：個人の Credential を結びつけている木に人を足すと、`FAILED_PRECONDITION` の `bound` に、マシン、slot、Credential を並べて返す。忘れ終えたマシンは数えない。
- **試験**：`crates/towa-api/tests/sharing.rs`。

### マシンの外でのログイン（段階 2g）

[マシンの外でのログイン](logins.md) のとおり、towa-api が OAuth App の device flow を行い、トークンを Credential の値として持つ。

| 操作 | パス | 権限 |
| --- | --- | --- |
| OAuth App の登録、消す | `PUT`、`DELETE /v1/oauth-apps/{name}` | `operator` |
| OAuth App を読む、一覧 | `GET /v1/oauth-apps/{name}`、`GET /v1/oauth-apps` | `credentials:write`（ログインできる人）か運用者（マシンのトークンは除く） |
| ログインを始める | `POST /v1/logins`（冪等キーが要る） | `credentials:write`。`project` を渡すと、その Project の `projects:admin`。共有の Credential のログインし直しも、その Project の `projects:admin`。途中のログインは一人 5 つまで（超えると `409`。同時に始めても、権限の元の行を押さえて一つずつ数える） |
| ログインを読む | `GET /v1/logins/{id}` | 始めた人（権限の元）の、`credentials:write` を持ち、ログインが共有する Project に届くトークンか、運用者。スコープのないトークンは、ログインを引く前に `403`。ほかは `404` |

- **マシンのトークン**：どの経路も `MACHINE_ROUTES` に入れていないので、`403` で断る。
- **表**：`oauth_apps`（運用者の資源）、`logins`（ログインの資源。`device_code` は封じて置き、終わると `user_code`、`verification_uri` と一緒に消す）、`credential_logins`（Credential ごとに一行。refresh token は封じて置く。アクセストークンの期限、次に更新する時刻 `refresh_ms`、失敗の回数と最後の誤り、`credential.login_refresh_failing` を出した時刻 `failing_ms`、借用）。
- **封の関連データ**：値は Credential の ID、refresh token は `<Credential の ID>/refresh_token`、`device_code` は `<ログインの ID>/device_code` で封じる。どれも、ほかの行や、ほかの種類の値としては開かない。
- **外への呼び出しとトランザクション**：`POST /v1/logins` は、冪等キーで送り直しかを確かめてから、トランザクションを開かずに device authorization のエンドポイントを呼び、答えを得てから、冪等キーの記録とログインを一つのトランザクションで書く。送り直しは、最初の応答を返し、OAuth App には問い合わせない。
- **常駐の処理**：`logins::spawn`（Webhook の送信と同じ形）。期限の来たログインと更新を、一回の実行ごとに 60 秒の借用（`lease_until_ms`、`lease_owner`）で押さえ、借用を持ったまま問い合わせ、答えを借用を条件にした一つのトランザクションで書く。問い合わせの時間は 25 秒までなので、借用のうちに終わる。借用は、まだ期限の来ている行にだけ取り、問い合わせの直前に延ばす（延ばせなければ問い合わせない）。同時に動かす実行は 8 まで、そのうちログインは 4 までで、各周期では更新を先に取る。答えの書き込みの試し直しは、借用の終わりの 5 秒前で打ち切る。止めるときは `Task::stop` で、実行中のものが書き終わるのを待つ。
- **行の順番**：Credential の値とトークンを書くトランザクション（完了、ログインし直し、更新、期限切れ）は、`credentials`（取り消されていないことを条件にした空の更新）、`credential_logins`、`credential_values`、イベントの順に行を押さえる。取り消しも同じ順で `credential_logins` と `credential_values` を消すので、PostgreSQL で互いに待ち合って止まらない。完了は、それより前に OAuth App の行を押さえる（OAuth App の変更と削除も、最初にその行を押さえる）。完了の時点で始めた人の principal、member、Project を確かめ直すのは読むだけで、行は押さえない。新しい Credential を作る完了は、その次に egress の版を上げる。
- **ログインし直しと更新**：ログインし直しは、`credential_logins` の借用と `failing_ms` も外す（`credential.login_recovered` は出さない）。実行中の更新は、借用を失って書けず、ログインし直しのトークンが残る。
- **towa-broker**：`Resolve` は、値と期限を一つの問い合わせで読む（更新は二つを一つのトランザクションで書く）。期限があれば値に `expires_at` を付け、`ttl` を期限までに縮める。期限を過ぎると、理由 `login-expired` で値を返さない。
- **誤りの種類**：OAuth App のエンドポイントが断るか応答しないと、`502` の `UPSTREAM_FAILED`。
- **試験**：`crates/towa-api/tests/logins.rs`、`crates/towa-broker/tests/transport.rs`。

### 外の broker への API（段階 2h）

[外の broker への約束と API](broker-api.md) のとおり、towa-api は、マシンの中のログインを預かる towa の外の broker に、gRPC のサービス `towa.source.v1alpha.Source`（`Check`、`List`、`Watch`）を提供する。
どの broker がどの secret source を名乗れるかは、運用者の資源にする。

| 操作 | パス | 権限 |
| --- | --- | --- |
| 登録を書く（全体を置き換える）、読む、消す | `PUT`、`GET`、`DELETE /v1/source-clients/{source}` | `operator` |

- **本文**：`{"names": ["oauth-broker.internal"], "unix": false}`。`names` は broker のクライアント証明書の SAN の DNS 名（小文字にそろえ、重なりを除く。32 個まで）。書いたとおりの文字列で照らし合わせるので、`*` は断る。`unix` を真にすると、Unix ソケットでつないだ broker が名乗れる。どちらもない登録は `400` で断る。
- **source**：egress の secret source で、型が `grpc` のもの（ないと `404`、型が違うと `400`）。towa-broker の source（`[broker] source`）は、towa-broker が自分で答えるので断る（`400`）。登録のある secret source は、消せず、型を `grpc` からほかに変えることもできない（どちらも `409`。先に登録を消す）。secret source の削除と、型を `grpc` 以外にする書き込みは、egress の版の次に、登録の書き込みと同じカウンターの行を上げて、並んで待つ。あとで `[broker] source` が登録のある名前に変わっても、その source は名乗れない（`PERMISSION_DENIED`）。
- **表と世代**：`source_clients`（source、`names` は JSON の文字列、`unix`、`generation`、作成と更新の時刻）。書くたびに（同じ内容でも）カウンターの行 `source_clients` を上げて、その値を `generation` にする。開いている `Watch` は、つないだときの世代と今の世代が違えば（行が消えても）閉じる。カウンターから取るので、消して作り直しても世代は違う。
- **イベント**：`source_client.changed`、`source_client.deleted`（Project を持たない）。
- **CLI**：`towa source-client put SOURCE --name N... [--unix]`、`show SOURCE`、`rm SOURCE`。

gRPC の待ち受けは、HTTP の API とは別で、設定の `[source_api]` にある場合だけ開く。

```toml
[source_api]
listen = "unix:/run/towa-api/source.sock"   # または "tcp:0.0.0.0:7443"
# tcp: では必須。client_ca はクライアント証明書を確かめる CA。
# [source_api.tls]
# cert = "/etc/towa-api/source.pem"
# key = "/etc/towa-api/source.key"         # 0600
# client_ca = "/etc/towa-api/brokers-ca.pem"
```

- **起動の条件**：`[broker]` が要る。binding の鍵を `key_files` の最初の鍵から導くためで、ないと起動しない。`listen` が `unix:` か `tcp:` でない、`unix:` に `[source_api.tls]` がある、`tcp:` に `[source_api.tls]` がない、鍵のファイルをほかの者が読める、ソケットにすでに何かが答えている、のどれでも起動しない。
- **Unix ソケット**：towa-broker と同じく、umask で最初から 0600 で作り、止めるときに消す。
- **誰か**：待ち受けの種類で決める。Unix ソケットは「Unix」、TCP は TLS のクライアント証明書（rustls が `client_ca` で確かめたもの）の葉の SAN の DNS 名（小文字）。証明書のない TCP の接続は TLS で断られる。要求ごとに、その `source` の登録を DB から読み、名乗れなければ `PERMISSION_DENIED`。登録のない source と、登録はあるが名乗れない source は、同じ答えである。
- **TLS の暗号の実装**：rustls が ring と aws-lc-rs の両方を持ち、既定がないと TLS の設定を作るところで panic するので、TCP の待ち受けを開くときに、プロセスの既定を aws-lc-rs にする（すでに決まっていれば、そのまま）。towa-broker の `tcp:` の待ち受けも同じ関数（`towa_api::tls::server_config`）を通る。
- **TLS のハンドシェイクの期限**：10 秒（`tls::HANDSHAKE`、tonic の `ServerTlsConfig::timeout`）。終わらない接続は閉じる。ハンドシェイクは接続ごとに並んで進むので、一つが止まってもほかの接続を待たせない。towa-broker の `tcp:` も同じ。
- **Check**：マシン（egress の network で、忘れていないもの）の欄が、その source と `ref` の Credential を、その Credential の slot に結びつけているかを、towa-broker の `Resolve` と同じ関数（`broker::check`）で判定する。読むのは、マシンの行、その source と `ref` の Credential の行、持ち主の行と member の行だけである。ほかの source の Credential は読まない。答えは、使える（`ASSIGNED` と binding）、止まっている（`PAUSED`。持ち主が無効、個人の Credential かマシンのトークンの持ち主が Project にいない）、それ以外（`NOT_ASSIGNED`）。止まっている理由より、戻らない理由（取り消し、ほかの Project のもの、ほかの人のもの、共有の木の個人の Credential）を先に見る。
- **binding**：HMAC-SHA256。鍵は、`[broker] key_files` の最初の鍵を鍵にした HMAC-SHA256 で、ラベル `towa source binding v1` から導く。値は、Credential の ID、マシンの ID、slot、木の共有の一覧を、それぞれ 8 バイトの長さを前に付けて並べたものである。一覧は、マシンの行の `shared_with`（principal の ID と `project`）を並べ替えて重なりを除き、項目ごとに 8 バイトの長さを前に付けたもの（個人の木では空、読めない一覧は `?` の 1 バイト。どの一覧の形とも重ならない）で、`sharing::canonical` が作る。一覧のどんな変更でも binding が変わり、前と同じ一覧に戻すと前の binding に戻る。`PAUSED` の割り当ても、戻ったときと同じ binding を `List` で返す（`Check` の `PAUSED` には付けない）。
- **一つのマシンに一つ**：マシンの作成、子の作成、egress の欄の変更で、一つのマシンの二つの slot に、同じ source と `ref` の Credential を結びつけることを `400` で断る。型が `grpc` の secret source の Credential だけが対象で、`env` や `file` の source のものは二つの slot に結びつけてよい。この規則より前にできた行は移行しない。`env` や `file` の source で二つの slot に結びつけたあと、その source の型を `grpc` に変えたときも、同じ形の行が残る。そうした行で一つのマシンに同じ source と `ref` の Credential が二つ以上結びついていると、`Check` は `NOT_ASSIGNED` を返し、`List` には出さない（どちらのログインか区別できないため）。
- **List**：一つのトランザクションで、egress の版を読んでから、組み立てと同じ `World` を読み、その source の割り当て（`ASSIGNED` と `PAUSED`）を返す。`World` は忘れたマシンを含まない。
- **Watch**：つないだ時点の egress の版を DB から読んで送る。以後、towa-api の中の一つの読み手が、1 秒ごとにカウンターの行（`egress` と `source_clients`）を一つの問い合わせで読み、egress の版が変われば送る。変わらなくても 30 秒ごとに今の版を送り直す。`source_clients` が変わると、同じ読み手が、そのあとに全 source の登録の世代（`source_clients` の `source` と `generation`）を読み直す。各 `Watch` は DB を読まず、読み手の読んだものと照らす。つないだときの世代の登録が、読んだ世代にない（違う世代か、行がない）と分かれば `ABORTED` で閉じる。ただし、読んだカウンターがその世代より小さいあいだは判断しない（世代の行はカウンターと同じトランザクションで書くので、カウンターがその値に届いてから読んだ行には、その書き込みが入っている）。登録が読めないとき（DB の誤り、接続の待ち切れ）は、ログに残して前に読んだものを保ち、次の回にまた読む。読めないことでは閉じない。towa-api が止まるときも閉じる。
- **DB に届かないとき**：`UNAVAILABLE`。broker は値を返さず、交換も通さない。
- **試験**：`crates/towa-api/tests/source_api.rs`（Unix ソケットと、mTLS の TCP。どちらの DB でも）、`crates/towa-broker/tests/transport.rs`（towa-broker の実行ファイルを `tcp:` と mTLS で起動して、`Resolve` を一つ呼ぶ）。

## Operation

段階 1c の操作は、Image の取り込みと削除である。段階 1g で commit（`commit_image`）を足した。
Machine の作成は操作にせず、冪等キーつきの資源の作成にする。
操作の ID は towa-api が決め、ノードの `StartOperation` にも同じ ID を使う（送り直しても二重にならない）。
段階 1c の操作は取り消せない（ノードのプロトコルに取り消しがまだない）。

Image の削除と、その Image を使う Template や Machine の作成は、どちらも最初に Image の行を更新する。
削除は行を `deleting` に変えてから参照を数え、作成は `ready` の行を条件に空の更新をする。
同じ行を更新する二つのトランザクションは、片方がもう片方を待ち、待ったほうは書かれた結果を見て判断する。
行を読むだけだと、PostgreSQL の既定の分離では両方が通り、消えた Image を指す Machine が残る（試験はこの競合を両方の DB で 50 回起こす）。

取り込みは、運用者が許可した registry からだけ受け付ける。
参照の registry は、towa-node が取りに行くときと同じパーサー（`towa_node_proto::reference`）で読む。別々に読むと、二つの読み方のずれを使って許可リストを抜けられる。
registry に書けるのはホストとポートだけで、`user@host` のような形は断る（URL にしたとき、`@` の前は利用者情報になり、別のホストに行くため）。
許可は、その registry を信頼するという意味である。registry はリダイレクトで別のホストから中身を返せ、認証の realm も registry が指定する。towa-node はそれに従う。

### Image の既定のユーザー

Image の `user` は、そのマシンの exec とファイルの書き込みが、ユーザーを指定しないときに使うユーザーである（空なら root）。
取り込み（`POST /v1/projects/{p}/images`）と commit は、省ける `user` を受け取り、イメージの設定の `User`（commit では元の Image の `user`）の代わりにする。

- **書き方**：名前、`uid`、`名前:group`、`uid:gid` のどれかで、英数字と `_`、`.`、`-` だけ（`-` で始めない）、65 文字まで。ほかは `400`（`INVALID_SPEC`）。`root` や `0` を指定すれば、イメージの設定が root でないユーザーを指していても root にできる。
- **名前は確かめない**：名前がイメージの `/etc/passwd` にあるかは、exec のときにゲストが確かめる。ないと、ユーザーを指定しない exec がすべて `SPAWN_FAILED` になる。
- **作るときだけ**：あとから変える API はない。同じ中身を取り込み直してもノードはブロックを分け合う（[ADR 4](../adr/0004-images.md) の 2026-12-12 の改訂の記録）ので、別のユーザーの Image は安く作れる。
- **記録**：Image の `user_override` に、取り込みや commit が指定した値を残す（指定しなければ `null`）。`user` は、指定した値か、イメージの設定の `User` か、元の Image の `user` である。commit で指定しなければ、`user_override` は `null` のまま、`user` は元の Image のものを引き継ぐ。
- **古いノード**：capability `image.user` を申告しないノードは、この欄を知らずに無視する。towa-api は、そのノードに置く取り込みと commit で `user` を指定されると `409`（`UNSUPPORTED`）で断る。受け付けたあと、ノードに送る前にノードが古い版に戻っていれば、Image を `failed`（`UNSUPPORTED`）にする。黙って別のユーザー（多くは root）で動かさないためである。
- **権限の境界ではない**：既定を変えるだけで、exec を呼べる者はどのユーザーでも指定できる（root を含む）。

## 制御ループ

制御ループは towa-api の中で、ノードごとに一本動く。
プロセスのメモリには何も頼らず、毎回 DB とノードの報告だけから次の手を決める。
ノードを呼ぶのは制御ループだけで、API のハンドラーは DB だけを書く。

1. ノードに接続し、`Hello`、`GetState`、`Watch` の順に呼ぶ。`Hello` の `node_id` が記録と違えば何も送らず、誤りをイベントにする（宛先の書き間違いで、別のノードに全マシンを作りに行かないため）。
2. DB の Machine を、ノードの宣言（`MachineSpec`）に写して `PutMachine` で送る。ノードが受け付けた世代が DB の世代と同じなら送らない。
3. ノードの報告が変わったら、観測した状態を DB に書き、変化をイベントにする。
4. DB の Image の取り込みと削除のうち、ノードで終わっていないものを `StartOperation` で送る。
5. 一定の間隔で、`Watch` が来なくても 2 と 4 をやり直す。

制御ループを起こすのは、ノードに伝えることが変わりうるコミット（望む状態、Image の取り込みと削除、egress の設定）だけである。
同じプロセスのコミットは二種類の起こし方を持つ。ノードに伝えることを変えうる API の書き込み（望む状態、Image の操作、egress の版、ノードの登録）は、イベントを読む者（イベントのストリーム、Webhook、ログイン）と制御ループの両方を起こす（`api::done`）。イベントを足すだけでノードに伝えることを変えない書き込み（`/connect`、Lease、Project の既定のプロファイル、Webhook、タグ、テンプレート、トークン、OAuth App、Credential の作成（マシンの egress が名指すまで組み立てに入らない）など）と、制御ループ自身の書き込み（ノードの報告、拒否のイベントなど）は、イベントを読む者だけを起こす（`api::appended`）。迷う書き込みは両方を起こす側に置く。
一つの手順（step）の書き込みは、ノードの報告から決まる分をまとめて一つのトランザクションにし、起こすのは手順の終わりに一度だけにする。ノードを呼ぶ書き込み（宣言、取り込みの開始など）は、呼んだ後にそれぞれのトランザクションで書く。
一つの手順は、egress の設定、マシン、Image の順に寄せる。ノードが egress の設定（`PutEgress`）を断っても（メッセージの上限の 16 MiB を超えた、ノードの store に書けなかったなど）、マシンと Image は続けて寄せ、断られたことはログに出す（2026-12-17 に変更）。egress の設定が届かないために、場所を空ける削除まで届かなくならないようにするためである。接続が切れたとき（`Unavailable` など）だけ、残りを試したあとで接続をやり直す。断られた版は 10 秒（`control::Config::egress_retry`）は送り直さず、新しい版はすぐに送る。すぐ断られたときは送った時点から数え、時間のかかったとき（`PutEgress` の待ち切れの 30 秒など）は断られた時点から数える。この記録はノードのループが接続をまたいで持つので、待ち切れで接続をやり直しても、同じ版をすぐには送り直さない。接続が切れただけのとき（`Unavailable`、`Unknown`）は記録せず、戻ったノードにはすぐ送る。
ほかのプロセスの towa-api のコミットでは起きないので、5 の間隔が最後の拠り所になる。

ノードが永続の誤り（送り直しても直らないもの）を返したら、Machine の状態とイベントに出し、送り直しを繰り返さない。
DB にないマシンがノードにいても、消さずにイベントにする（引き取るだけで、殺して合わせない）。

段階 1c ではノードは一台で、Machine は作成のときにそのノードに置く。
配置は段階 4 で作る。

ノードの登録は、運用者が宛先を towa-api に登録し、towa-api の側からつなぐ形にした（[計画](../plan.md)では towa-node の側から登録する形を想定していた）。
段階 1c の towa-api と towa-node は、どちらも loopback でしか待ち受けないので、同じホストに置く。
ノードを別のホストに置く段階 4 で、ノードの側からつなぐ形に替える（2026-12-22 に決定）。ホストをまたぐ接続の認証は、そのときに決める。

一つのノードは一つの行で登録する。
二つの行が同じノードを指すと、それぞれが自分の Machine だけの egress の設定を送り、互いに上書きするからである。
登録のときは、宛先を一つの書き方（ホストを小文字に、既定のポートと末尾の `/` を補う）にして比べ、同じ宛先がすでにあれば `409 already_exists` で断る。
別の書き方の宛先（`127.0.0.1` と `localhost` など）は、最初の `Hello` の `node_id` で見分ける。
`node_id` は DB で一意で、別の行がすでにその `node_id` を持っていれば、後の行には何も送らず、`node.mismatch`（`data.registered_as` に先の行の ID）を出す。
この一意の制約を足した移行は、すでに同じ `node_id` を持つ行があれば、古い行（作成が早い行）にだけ残し、新しい行の `node_id` を空にする。新しい行は次の `Hello` で断られる。

Machine の作成は、Image の行に続いて、置くノードの行を更新してから、ノードの使用量を数える。
同じノードへの作成が同時に来ても、後のほうは先のほうの Machine を数えるので、容量を超えて置かない。
vCPU とメモリは、動いているか、動かそうとしている Machine の分だけを数える。
ストレージの残りが少ないノードには置かない（どちらも[容量の数え方](capacity.md)）。

ノードが Image の削除に失敗したら、操作を失敗にし、Image を `failed` に戻す（ノードには残り、新しい Machine には使えない）。削除は、新しい操作として頼み直せる。

段階 1c は、towa-api を一つだけ動かす前提である。
二つ動かすと、制御ループが同じノードに二本ずつ動く。
宣言は世代つきなので二重に送っても害はなく、観測の書き込みと `machine.observed`、`machine.deleted` のイベントは、読んだ値を条件にした更新で片方だけが書く。
それでも、取り込みの完了などに重複が残りうるので、複数の towa-api（ノードごとの担当の取り合い）は未対応とする。

同じことの繰り返しになるイベントが二つ残っている。
`node.mismatch` と `node.unknown_machine` は、セッションを張り直すたびに出る。

## Event

イベントは、DB に書いた連番つきの記録である。

- 読むのは `GET /v1/events?after=<連番>`（一覧）と `GET /v1/events/stream`（SSE。`Last-Event-ID` か `after` で続きから）。
- 読めるのは、トークンで読める Project のイベントだけである。SSE は、呼び出し元の Principal のメンバーシップが変わるイベントのところで、読める Project を数え直す（加わった Project のイベントを、その時点から落とさないため）。
- 読める Project（運用者には Project のないイベントも）とマシンのトークンの系統は、DB の問い合わせで選ぶ（`events_project` の索引）。SSE は、呼び出し元の Principal のメンバーシップが変わるイベントを Project によらず読み、そのときだけ読める Project を数え直す。決まった間隔で数え直すことはしない（トークンがまだ有効かは 10 秒ごとに確かめる）。
- 要求から生じたイベントには、権限の元、持ち主、トークンの ID を記録する。監査ログはイベントの写しにする（[計画](../plan.md#中核の概念)）。
- 新しいイベントは、同じプロセスの中では通知で、別のプロセスに対しては短い間隔の読み直しで届ける（PostgreSQL の `LISTEN` は後で足せる）。

### 保持

イベントと egress の grant は、設定の `retention_days`（既定 90 日。0 なら消さない）より古くなると消す（2026-12-17、P58）。
towa-api が 1 時間ごとに、冪等キーの掃除と同じタスクで消す。

- **イベント**：`time_ms` が保持期間より古く、しかもそのイベントの Project のすべての Webhook（止まっているものも含む）のカーソルがその番号に届いているものを消す。Webhook は自分の Project のイベントをすべて受け取るので、受け取る前に消えることはない。止まっている Webhook は、`PATCH` で `enabled: true` にすると止まった所から送り直すので、それまでその Project のイベントを残す。いつまでも止めておくと、その Project のイベントは消えない。Project のないイベントは、古さだけで消す。
- **grant**：取り消してから（`revoked_ms`）保持期間が経ったものと、期限が切れて `machine.egress_grant_expired` を出し終え、その期限から保持期間が経ったものを消す。マシンを消して（忘れて）から保持期間が経ったマシンの grant も消す（マシンを消しても grant は取り消されないため）。取り消した時刻を記録する前に取り消したものは、最初の掃除のときに取り消したものとして時刻を入れ、そこから数える。期限のない grant は、取り消すかマシンを消すまで消さない。消した grant は、`DELETE /v1/grants/{id}` でも `404` になる（消す前は、取り消し済みでも `204`）。
- **一度に消す数**：1000 行ずつ、それぞれ短いトランザクションで消す。大きな表を一つの長いトランザクションで押さえないためである。イベントは `events_time` の索引で古いものを引く。grant は、消す条件（取り消し、期限切れ、マシンの忘却）ごとに分けて、それぞれの索引（`grants_revoked`、`grants_ended`、`grants_machine`）で引く。条件を OR でまとめると、どちらの DB でも表全体を読むためである。
- **読む側への知らせ**：消したイベントの最大の番号を、Project ごとに `event_prune_marks` に持ち（Project のないイベントは空の文字列を鍵にする）、消すのと同じトランザクションで上げる。一覧の応答の `oldest` は、呼び出し元が読める範囲の最大の番号の次の番号である（この番号から後の、呼び出し元が読めるイベントはすべて残っている）。読める範囲は、読める Project（`project` で絞ったときはその Project、`machine` を渡したときはそのマシンの Project）と、運用者では Project のないイベントである。`after + 1 < oldest` なら、読む前に消えたイベントがある。Project ごとに持つのは、Webhook が止まっている Project のイベントは残り、ほかの Project のイベントだけが消えることがあるためである。全体で一つの番号にすると、イベントがすべて残っている Project を読む者にも、消えたと知らせてしまう（2026-12-17、レビューで直した。それまでの一つの番号は、移行のときにすべての Project と Project のないイベントの番号として引き継ぐ）。Webhook が残しているイベントがあるので、`oldest` より前のイベントが返ることもある。一覧とストリームは、読めるイベントを最後まで読んだら、カーソルを書き終えた最後の番号まで進める（読めないイベントを飛ばした分も含む）。静かな Project だけを読む者のカーソルが、ほかの Project の消えたイベントの手前に取り残され、消えていない自分のイベントについて知らせを受け続けないためである。SSE は、読む位置より後が消えていたら、その位置からのイベントより先に、`id` のないフレーム（`event: gap`、`data` は `{"after": ..., "oldest": ...}`）を送る。`after` と `oldest` のあいだのイベントのいくつかが欠けている、という意味であり、知らせの後に `oldest` より前の番号のイベントが続くことがある。同じ `oldest` は一度だけ知らせる。CLI（`towa events --follow`）は、これを標準エラー出力に出す。誤りで断る形にしなかったのは、`after` を省いた読み始めと区別できず、消えた後の読み直しの手段がなくなるためである。
- **監査**：監査ログはイベントの写しなので（上記）、保持期間を過ぎた監査の記録も消える。長く残すには、Webhook で外に書き出す（Webhook が受け取るまでは消さない）か、`retention_days` を長くするか 0 にする。Project のないイベント（主体やノードなど、運用者向けのもの）は Webhook で送られないので、残すには `GET /v1/events` で読んで外に書き出す。

## HTTP の形

- 資源は `/v1/` の下に置く。Project に属する資源は `/v1/projects/{project}/machines` のように Project の下に置き、ID での取得は `/v1/machines/{id}` のように短い形も持つ。
- 誤りは `{"error": {"kind": "...", "message": "...", ...}}` の形にし、`kind` はノードのプロトコルの誤りの種類に合わせた機械が読める名前にする。
- 一覧のページ分けは、段階 1c では作らず、全件を返す（イベントの一覧だけは `after` と `limit` で分かれる）。
- OpenAPI の仕様は [docs/openapi.yaml](../openapi.yaml) に手で書く（2026-12-16 から。towa-web が型をここから作る）。ハンドラーは JSON を手で組むので、仕様はコードから生成しない。`scripts/check-openapi.py` が、仕様の操作（メソッドとパス）とハンドラーの経路が一致することを確かめる。本文の形は確かめないので、応答を変えたら仕様も直す。

## 試験

- `crates/towa-api/tests`：SQLite と PostgreSQL（`scripts/pg.sh up` で立てる使い捨てのコンテナ）の両方で、同じ試験を回す。相手の towa-node は、本物のライブラリと偽のランタイムで、同じプロセスの中に立てる。towa-api と towa-node は、それぞれ自分の tokio のランタイムで動かし、落とすときはランタイムごと捨てる（プロセスが死んだときと同じく、接続も消える）。
- `scripts/e2e-test.sh [postgres]`：段階 1c の完了条件。sagit で本物の towa-api、towa-node、CLI を動かし、Firecracker と gVisor のマシンが、towa-api と towa-node をそれぞれ（と両方を同時に）SIGKILL しても同じ pid のまま動き続け、宣言した状態に収束することを確かめる。
  続けて段階 1d の完了条件（`scripts/e2e/1d.sh`）を確かめる。PTY セッションが towa-api の SIGKILL で切れないこと、抜けたあとと towa-node の SIGKILL で切れたあとに、表示された位置から欠けも重なりもなく読み続けられること、ファイルの往復、exec の終了コード、Lease である。
