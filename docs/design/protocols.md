# ノードとのプロトコルと、ゲストとのプロトコル

段階 1a で towa-node を書き始める前に、towa-node が守る二つの契約を決める。

- **ノードのプロトコル**：towa-api（段階 1a では試験用のクライアント）と towa-node のあいだ。
- **ゲストのプロトコル**：towa-node と towa-guest-agent のあいだ。

どちらも、計画で決めたとおり、自己記述の形式で別のクレートに定義し、版をパッケージ名で表し、接続の最初に capability を交換する（[計画](../plan.md#構成)、[教訓 11](../lessons-from-chloe.md#11-controller-と-node-のプロトコルが内部構造体の共有)、[教訓 12](../lessons-from-chloe.md#12-ゲストとのプロトコルの版が働いていない)）。

## 形式と通信路

どちらも protobuf で定義し、gRPC（Rust では tonic）で話す。

- ノードのプロトコルは、mTLS の上の gRPC にする。towa-node が待ち受け、towa-api が接続する。towa-node から towa-api への登録（段階 1c）は、別の小さな呼び出しにする。
  2026-12-22 に、ノードを towa-api と別のホストに置く段階では、towa-node の側からつなぐ形に替えると決めた。つないだ後の呼び出しの向きと、データプレーンの中継の形は、そのときに設計する。
- ゲストのプロトコルは、Firecracker では vsock、gVisor では Unix ソケットの上の gRPC にする（[ADR 4](../adr/0004-images.md)）。towa-guest-agent が待ち受け、towa-node が接続する。

gRPC にするのは、二つのプロトコルで同じ道具（スキーマの互換の検査、ストリーム、期限、取り消し）を使え、exec の入出力のような双方向のストリームを自前の枠組みなしに書けるためである。
代わりに、towa-guest-agent の static なバイナリが数 MB 大きくなる。initramfs に入れるので、これは問題にならない。

## ノードのプロトコルは宣言的にする

ノードのプロトコルの中心は、「このマシンをこの状態にせよ」という宣言である。
towa-node は宣言を受け取って自分で状態を寄せ、寄せた結果を報告する。
ADR 3 の「望む状態と世代、制御ループ、観測した状態はキャッシュ」を、ノードの側でも同じ形で持つ。

命令的に（「起動せよ」「止めよ」を一つずつ）する案も考えられるが、取らない。
命令的にすると、towa-node の再起動や接続の切断のたびに、どの命令が終わっていたかを両側で突き合わせる手順が要り、chloe の状態の持ち主が割れた問題（[教訓 2](../lessons-from-chloe.md#2-状態の持ち主が三か所に割れている)）がノードとのあいだで起きるためである。

### 宣言と報告

定義は [`proto/towa/node/v1/node.proto`](../../proto/towa/node/v1/node.proto) にある。

```proto
service Node {
  rpc Hello(HelloRequest) returns (HelloResponse);                 // capability、runtime class と指紋、容量
  rpc PutMachine(PutMachineRequest) returns (PutMachineResponse);  // 宣言。冪等
  rpc ForgetMachine(ForgetMachineRequest) returns (ForgetMachineResponse); // 消したマシンの tombstone を捨てる
  rpc GetState(GetStateRequest) returns (NodeState);               // 全体と revision
  rpc Watch(WatchRequest) returns (stream Event);                  // revision より後の変化
  rpc StartOperation(StartOperationRequest) returns (Operation);   // 状態でない行為
}
```

- `PutMachine` は、同じ `id` と `generation` で何度送っても同じ結果になる。古い `generation` の宣言は、種類つきの誤り（`STALE_GENERATION`）で断る。
- `runtime_class`、`image_id`、`resources.disk_bytes`、`hostname` は作るときに決まり、変えた宣言は `INVALID_SPEC` で断る。ディスクを作ったあとで広げると、テナントが書いたファイルシステムをホストの道具で触ることになるためである。`resources` の残りと `network` は、受け付け済みの宣言が `STOPPED` で、マシンが動いていないあいだだけ変えられ、変えた値は次の起動で効く。動いているあいだも受け付けると、マシンが古い資源のまま新しい世代を寄せ終えたと報告することになり、towa-api から区別できないためである。
- 宣言を受け付けたことと、寄せ終えたことは別である。`PutMachine` はすぐに返り、寄せ終えたかは `MachineStatus` の `observed_generation` で分かる。
- `SUSPENDED` の宣言は、runtime class が capability `suspend` を申告していなければ `UNSUPPORTED` で断る（段階 1f から、Firecracker と gVisor は申告する）。suspend したマシンの phase は `SUSPENDED` で、イメージはノードの上に残る。`RUNNING` に戻すと、イメージを作った runtime の指紋（`RuntimeClass.fingerprint`）が今と同じときだけ戻し、違えば `restore_policy` に従う（`REQUIRE` なら `RESTORE_INCOMPATIBLE` でイメージを残し、`COLD_BOOT` ならイメージを捨てて起動し直す）。結果は `MachineStatus.last_restore` に出す。`STOPPED` か `DELETED` にするとイメージを捨てる。`STOPPED` のマシンを `SUSPENDED` にしても、動いていないので何もしない。suspend のイメージがあるあいだは、`resources` と `network` を変えられない。
- `MachineStatus.running_execs` は、マシンの中で動いている exec の数（PTY セッションを含む）である。capability `machine.execs` を申告するノードだけが入れ、running でないマシンでは 0 である。towa-api は暗黙の Lease として数える（[マシンの中の操作](machine-ops.md#lease)）。
- ゲストのエージェントが capability `restore` を申告していなければ（段階 1f より前の版）、suspend を `UNSUPPORTED` で断り、マシンは動いたままにする。止めて起動し直すと、新しいエージェントになる。
- `network.mode` が `MANAGED` の宣言は、runtime class が capability `egress.managed` を申告していなければ `UNSUPPORTED` で断る（段階 1e から、Firecracker と gVisor は申告する）。egress の設定は `PutEgress` で別に受け取り、kanata に適用した結果は `NodeStatus.egress`（受け取った版、適用できた版、適用できなかった理由）に出す。適用の結果が変わるたびに、`Watch` に `Node` のイベントが出る。拒否は `ReadDenials` で、kanata のカーソルのまま読む（[egress](egress.md)）。
- `PutMachine` がその場で断るのは、宣言とノードの記録だけで決まる誤りである：`STALE_GENERATION`、`ALREADY_EXISTS`、`INVALID_SPEC`、`UNSUPPORTED`、`IMAGE_NOT_FOUND`（記録にない Image、`DELETING` の Image）。取り込み中の Image を指す宣言は受け付け、取り込みが終わるまで寄せを待つ。ノードの実体に依る誤り（`NO_CAPACITY`、`GUEST_UNREACHABLE`、`NODE_UNHEALTHY` など）は、受け付けてから `MachineStatus.error` で報告する。
- 寄せの状態は次の三つで読む。
  - 寄せている：condition の `Reconciling` が真。途中で失敗していれば `error` を持ち、間隔を空けてやり直す。一度寄せ終えたマシンが落ちて起動し直すときもこれにあたるので、`observed_generation` が `generation` と等しいまま `Reconciling` が真になることがある。
  - 寄せ終えた：`observed_generation` が `generation` と等しく、`Reconciling` が偽で、`error` がない。
  - 諦めた：`observed_generation` が `generation` と等しく、`Reconciling` が偽で、`error` がある。宣言が変わるまでやり直さない。towa-node が諦めるのは、宣言を変えない限り直らない誤り（寄せてから分かった `INVALID_SPEC` など）のときだけである。
- towa-node はマシンごとに寄せのループを一つ持ち、宣言が届いたとき、決まった間隔（`resync`、既定 60 秒）ごと、動いているマシンのプロセスがなくなったときに、マシンを見直す（2026-12-17 に変更、以前は 10 秒ごと）。プロセスがなくなったことは、runtime class が cgroup の `cgroup.events` で知らせる（`Runtime::ended`。Firecracker と gVisor が知らせる）。落ちたマシンを、間隔を待たずに見つけて起動し直すためである。知らせのない class のマシンは、間隔ごとにだけ見直す。
- towa-node を再起動すると、`observed_generation` は 0 から数え直し、すべてのマシンを寄せ直す。諦めた誤りも覚えていないので、もう一度試してから諦め直す。何を諦めたかを永続的な状態に持たないのは、再起動の原因になった不具合が直っていれば、試し直すほうが望ましいためである。
- towa-node は宣言を自分の永続的な状態に書いてから返す。towa-node を再起動しても、宣言を失わない。
- 消したマシンは、`id` と世代だけを tombstone として残す。消したあとに古い宣言が届いても、マシンを作り直さない。tombstone は、towa-api が `ForgetMachine` を呼んだときに捨て、`machine_removed` のイベントで報告する。時間で捨てると、長く切れていた towa-api が古い宣言を送り直したときにマシンが作り直されるためである。捨てたあとに古い宣言が届いたときも同じことが起きるので、そのマシンへの送り途中の宣言がもうないと分かってから `ForgetMachine` を呼ぶのは towa-api の責任とする。
- 削除（`DELETED` の宣言）を受け付けたあとは、削除を終える前でも、新しい世代で `RUNNING`、`STOPPED`、`SUSPENDED` を宣言すると `INVALID_SPEC` で断る（2026-12-17 に追加）。受け付けると、止めかけたマシンを Image から作り直してしまい、削除を求めた側の意図と違うためである。削除を終えたあとと同じく、ID を使い直すには `ForgetMachine` のあとで宣言する。新しい世代の `DELETED` は受け付ける。
- マシン、Image、操作、ノードの状態の変化は、ノードの中で一つの連番（`revision`）を持つ。towa-api は接続のたびに `GetState` で全体とその時点の `revision` を取り、`Watch` でその後の変化を受ける。マシンと操作で流れを分けると、二つの流れのあいだの前後が分からなくなるので、一つにした。`revision` が古すぎれば `REVISION_EXPIRED` で断り、towa-api は `GetState` からやり直す。
- towa-node は `revision` の上限だけを永続的な状態に書き、上限を 1024 ずつ上げる（2026-12-17 に変更）。phase のように報告するだけの変化に、変化ごとの書き込み（fsync）が要らないようにするためである。再起動のあとは上限から数えるので、`revision` は飛ぶことがあるが、戻らず、同じ値を二度使わない。

### 状態でない行為は操作にする

Checkpoint の作成、フォーク、Image の取り込み、commit は、ADR 3 のとおり操作として扱う。
操作は、towa-api が決めた ID（冪等キーを兼ねる）と種類と引数を持ち、`StartOperation` を同じ ID で送り直しても二重に行わない。
進み具合と結果は `Watch` で報告する。
段階 1a の操作は、OCI イメージからの Image の取り込みと、Image の削除だけである。
段階 1g で `CommitImage`（stopped のマシンのディスクから Image を作る）を足した。マシンの宣言がその世代で `STOPPED` で、phase も `STOPPED` に寄せ終えていなければ `MACHINE_NOT_STOPPED` で断る。操作が終わるまで、ノードはそのマシンを起動も削除もしない（condition の理由は `Committing`）。ノードは capability `image.commit` を申告する。commit した Image は、元のマシンの runtime class が `disk.guest_blocks` を申告していれば（Firecracker）、またはその親が `guest_written` なら、`Image.guest_written` になる。`disk.guest_blocks` を申告しない class のマシンには、`guest_written` の Image を断る（`UNSUPPORTED`）。
取り込み元を指定できる者は、ノードに任意の URL へ GET させられる（registry が返す `WWW-Authenticate` の realm とリダイレクトを含む）。towa-node は取り込み元を絞らないので、許す registry を絞るのは towa-api の責任とする。
取り込みは、イメージの設定の `User` を `Image.user` に記録する。`Env` と `WorkingDir` はまだ使わない。
`ImportImage.user` と `CommitImage.user` が空でなければ、イメージの設定の `User`（commit では元の Image の `user`）の代わりに、それを `Image.user` にする（2026-12-12 に追加。ノードは capability `image.user` を申告する）。書き方は名前、`uid`、`名前:group`、`uid:gid` で、ほかは `INVALID_SPEC` で断る（判定は `towa_node_proto::user_spec_ok` を towa-api と共有する）。名前がイメージの `/etc/passwd` にあるかは確かめない。
指定した値はその Image だけのもので、同じ中身の取り込みのブロックを分け合う記録（中身の鍵ごとの記録）には入れない。入れると、同じイメージを取り込んだほかの Project の Image が、その値を引き継いでしまう。
この capability を申告しない古いノードは、欄を知らずに無視するので、towa-api が指定を断る。受け付けたあと、ノードに送るまでのあいだにノードが古い版に戻ったときも、送る前に確かめ直し、Image を `UNSUPPORTED` で失敗にする。
`Env` は後で渡せるようにする（2026-12-09 に決定）。経路はゲストのプロトコルの `Configure` の `env` で、exec の `env` がそれに重なる。そのときに、Image の `Env` を取り込みで記録するか、towa-api の宣言から渡すかを決める。
使っているマシンがある Image を消す操作は、Image を `DELETING` にして、マシンがなくなるまで待つ。
消すことに失敗した操作は、Image を `READY` に戻す（2026-12-17 に追加。それまでは `DELETING` のまま残った）。同じ Image を消す操作が二つあれば、順に行い、後の操作は Image がもうなければそのまま成功する。失敗した操作のあとにまだ待っている操作があるあいだは、`DELETING` のままにする。
終わった操作は、ノードの設定 `operation_retention`（既定 1 時間）のあいだ `GetState` に載る。ノードの永続的な状態には、それより長い `operation_memory`（既定 7 日）のあいだ残り、そのあいだに同じ ID で `StartOperation` を送ると、行わずに終わった操作を返す。towa-api が保持期間より長く止まっていても、commit や削除を二度行わないためである。`operation_memory` を過ぎると消え、そのあとに同じ ID で送ると新しい操作として行う（2026-12-17 に追加）。
同じ中身の Image が既にノードにあれば、取り込みはダウンロードせず、そのディスクの thin のスナップショットとして Image を作る（2026-12-12。[ADR 4 の改訂の記録](../adr/0004-images.md#改訂の記録)）。このときの `Image.digest` と `size_bytes` は元の Image と同じになる。`Image.user` は、その取り込みが `user` を指定していればそれ、なければイメージの設定の `User` で、元の Image に指定された値は引き継がない。Image はそれぞれ自分のディスクを持つので、消す操作は今までどおり Image ごとに行う。

### マシンの中の操作はデータプレーンに分ける

exec、PTY セッション、ファイル、ポートの転送は、マシンの状態の宣言とは別の gRPC のサービス（`Data`）にする。
上位層は、towa-api が発行した短い期限のトークンで、このサービスに直接つなぐ（計画の「データプレーンの入口」）。
段階 1a では、試験用のクライアントが exec だけを使う（[`data.proto`](../../proto/towa/node/v1/data.proto)）。
exec の流れの最初のメッセージは、新しく始める `start` か、切断のあとに出力の位置を指定して続きを読む `attach` のどちらかにする。

towa-node は exec の状態を持たず、トークンとマシンを確かめてから流れを towa-guest-agent に中継する。
exec の ID と出力のバッファは towa-guest-agent が持つので、exec は接続が切れても、towa-node が再起動しても動き続ける。
exec の流れの約束は次のとおりである。

- 段階 1a のトークンは、試験用の一つの固定の鍵である。ない、または違えば `UNAUTHENTICATED` で断る。
- クライアントが送る側を閉じても、exec は終わらず、stdin も閉じない。stdin を閉じるのは `close_stdin` だけである。
- stdout と stderr の位置は、それぞれの流れにプロセスが書いたバイトの通し番号で、互いに独立している。出力の末尾より先の位置を求める `attach` は `INVALID_ARGUMENT` で断る。
- `exit` は最後のメッセージで、両方の出力を出し切ってから送る。プロセスが終わったあとも、残したものが出力の管を開けたままなら、1 秒待って打ち切る。
- 終わった exec にも `attach` でき、残りの出力と `exit` を返す。終わった exec は、マシンごとに新しいものから一定の数だけ残す。
- マシンが止まると、開いている流れは `GUEST_UNREACHABLE` で終わり、そのマシンの exec はすべて消える。そのあとの `attach` は `EXEC_NOT_FOUND` になる。
- `user` が空の `start` は、Image の既定のユーザー（`Image.user`。取り込みや commit が指定した値、なければイメージの設定の `User` か元の Image のもの）で動かす。それも空なら root である。ユーザーは名前、`uid`、`名前:gid`、`uid:gid` で書ける。
- `signal` は、exec のプロセスと、それが始めたもの（同じプロセスグループ）に送る。stdin を読まないプロセスに書き込みが詰まっているあいだは、同じ流れの `signal` も届かないので、別の `attach` から送る。

`ListExecs` は、マシンの exec の一覧を返す。
端末から抜けた人や接続を失った人が、exec の ID と出力の位置を知って `attach` し直すためにある。

- 一覧には、動いている exec と、残している終わった exec（既定で新しいものから 256 個まで、出力の合計が 16 MiB を超えたら古いものから忘れる。最も新しい一つは必ず残す）を、始めた順の新しいものから並べる。
- それぞれに、ID、`argv`（合わせて 4 KiB まで。超えた分は切り詰め、`argv_truncated` を立てる）、`tty`、`user`、`cwd`、状態（`RUNNING` か `EXITED`）、終わったものは終了コードかシグナル、始めた時刻を持つ。
- 始めた時刻は、マシンの中の時計による UNIX の ms である。restore で時計が合わせ直されることがあるので、並びは時刻ではなく始めた順で決める。
- 一覧の大きさは、残す終わった exec の数と `argv` の上限で抑える。動いている exec の数には上限がないので、長い `argv` の exec を千ほども同時に動かすと、一覧が gRPC のメッセージの上限を超えて `RESOURCE_EXHAUSTED` になる。
- stdout と stderr の末尾の位置（`stdout_end`、`stderr_end`）も返す。これを `attach` の位置に渡すと、これから書かれる出力だけを読み、0 を渡すと残っている出力をすべて読む。
- `EXITED` になるのは、プロセスが終わり、出力をバッファに入れ終えてからである（`exit` を送るときと同じ）。
- 呼ぶには、exec と同じ操作（`exec`）を許すトークンが要る。新しい操作や scope は作らない。
- 共有したマシンでは、exec を許された人には、ほかの人が始めた exec も見える。exec の ID を知っていれば誰でも `attach` できるのと同じ境界で、マシンの root としての操作の一つとして扱う。
- 一覧は towa-guest-agent が持つ表から作るので、マシンが止まると空になる。

`ConnectPort` は、マシンの中のループバックのポートへの TCP 接続を一本中継する（ポートの転送）。
towa-node はここでも状態を持たず、トークン（操作 `port`）とマシンを確かめてから、流れを towa-guest-agent に中継する。
towa-guest-agent がマシンの中で `127.0.0.1`（断られたら `[::1]`）につなぎ、プロトコルにアドレスの欄はない。
半分の close は、両方の向きとも明示のメッセージ（`close_write`、`eof`）で伝える。
流れの約束、上限、互換は [マシンの中の操作](machine-ops.md#ポートの転送) に書く。

### ノードの実装の詳細を出さない

メッセージには、Firecracker、gVisor、dm-thin、jailer、netns の言葉を出さない。

- ランタイムは、`Hello` で申告された不透明な `runtime_class` の名前と capability の集まりで表す。段階 1b から、`firecracker` と `gvisor` の二つがある。名前の裏の違いは [runtime class の違い](runtime-classes.md) に記録する。マシンの `runtime_class` は、作ったあとで変えられない（二つの class は同じディスクを見るので、変えるとディスクを取り合う）。
- ディスクは `image_id` と Volume の ID（段階 3。段階 1a の proto では番号だけ確保してある）で表し、thin のボリュームの番号は出さない。スナップショットと複製の速さは、ストレージの capability として申告する（[ADR 1](../adr/0001-disk-model.md)）。
- ノードの上のアドレス（`10.77.x.y`）も出さない。egress の身元は `NetworkSpec` の中の不透明な値で表し、kanata のクライアントとの対応は towa-node が持つ。

### 誤りの種類

誤りは、gRPC の状態の符号に加えて、towa の誤りの種類を持つ。
種類は gRPC の慣例（richer error model）に従い、状態の details に入れた `google.rpc.Status` の `google.rpc.ErrorInfo` で表す。
`domain` は `node.towa`（ゲストは `guest.towa`）、`reason` は下の表の名前である。
独自のメッセージを details にそのまま入れると、tonic 以外のクライアントがそれを `google.rpc.Status` として読み違えるためである。

| 種類 | 意味 |
| --- | --- |
| `NOT_DELETED` | 消し終えていないマシンを `ForgetMachine` しようとした |
| `ALREADY_EXISTS` | 同じ ID で、中身の違う宣言や操作が来た |
| `STALE_GENERATION` | すでに受け付けたものより古い世代の宣言 |
| `INVALID_SPEC` | 変えられないフィールドを変えた、値が範囲外など |
| `UNSUPPORTED` | 申告していない runtime class や capability を使う宣言 |
| `NO_CAPACITY` | メモリ、vCPU、ディスク、アドレスが足りない。`MachineStatus.error` にあるときは、空くのを待っている（[容量の数え方](capacity.md)） |
| `IMAGE_NOT_FOUND` | ノードが持っていない Image（`DELETING` のものを含む） |
| `NODE_UNHEALTHY` | ストレージが読み込み専用になっているなど、ノードが新しい仕事を受けられない |
| `GUEST_UNREACHABLE` | ゲストが応答しない、ゲストとの接続が切れた（報告の `conditions` にも出す） |
| `REVISION_EXPIRED` | `Watch` の `from_revision` が古すぎる |
| `SOURCE_UNAVAILABLE` | Image の取り込み元に届かない、見つからない |
| `INTERNAL` | 上のどれにも当たらない、ノードの中の失敗 |
| `MACHINE_NOT_FOUND` | `Data`：記録にないマシン、消したマシン |
| `MACHINE_NOT_RUNNING` | `Data`：動いていないマシン |
| `EXEC_NOT_FOUND` | `Data`：attach した exec がない（マシンの停止で消えたなど） |
| `SPAWN_FAILED` | `Data`：コマンドが見つからない、ユーザーがいないなど |
| `INVALID_ARGUMENT` | `Data`：要求が不正（最初のメッセージが start でも attach でもない、出力の末尾より先の位置など） |
| `UNAUTHENTICATED` | `Data`：トークンがない、または違う |
| `CONNECTION_REFUSED` | `Data`：転送するマシンの中のポートで、何も待ち受けていない |
| `CONNECTION_RESET` | `Data`：転送しているマシンの中の接続が、途中で切られた |

ゲストのプロトコルも同じ形の誤り（`towa.guest.v1.ErrorDetail`）を持つ。

## ゲストのプロトコル

定義は [`proto/towa/guest/v1/guest.proto`](../../proto/towa/guest/v1/guest.proto) にある。

```proto
service Guest {
  rpc Hello(HelloRequest) returns (HelloResponse);                         // capability、マシンの ID
  rpc Configure(ConfigureRequest) returns (ConfigureResponse);             // ネットワーク、時刻、名前解決、CA、環境変数、ファイル
  rpc NotifyRestored(NotifyRestoredRequest) returns (NotifyRestoredResponse); // restore とフォークのフック
  rpc Exec(stream ExecRequest) returns (stream ExecResponse);              // 最初が start か attach
  rpc ListExecs(ListExecsRequest) returns (ListExecsResponse);             // exec の一覧（capability "exec.list"）
  rpc ConnectPort(stream PortRequest) returns (stream PortResponse);       // ループバックのポートへの接続（capability "port.connect"）
  rpc Shutdown(ShutdownRequest) returns (ShutdownResponse);
}
```

exec のメッセージはノードの `Data.Exec` と同じ形にするが、型は共有しない。
共有すると、上位層に見せる契約とゲストとの契約が一緒にしか変えられなくなるためである。

- 接続はいつ切れてもよいものとして扱う。Firecracker は restore のときに vsock の接続をすべて閉じ、ゲストの待ち受けだけが残る（Firecracker の文書の「Vsock device reset」）。towa-node は restore のたびにつなぎ直し、`Hello` からやり直す。
- `Hello` の `machine_id` が、ディスクに記録された前回のマシンの ID と違えば、towa-guest-agent は応答する前にマシンに固有の状態を作り直す（段階 1g、capability `identity`。[ADR 4](../adr/0004-images.md)）。towa-node は、起動の待ち合わせの `Hello` でマシンの ID を渡し、それより前にマシンの中で何も動かさない。ID を渡さない `Hello` は何もしない。作り直しは要求とは別のタスクで行うので、towa-node が待ちきれずに `Hello` を送り直しても、二重には行わない。
- `NotifyRestored`（段階 1f）は、復元の直後に、`Configure` より前に呼ぶ。towa-guest-agent は時計をホストの時刻に合わせる（50 ms 以内ならそのまま）。gVisor のように時計を変えられないゲストでは、2 秒以内のずれなら成功にする。
- gVisor は、ホストに bind したソケット（towa-guest-agent の待ち受け）を持つサンドボックスを checkpoint できない。そこで towa-node は runsc の `--save-restore-exec-argv` で、checkpoint の直前と restore の直後に、サンドボックスの中で `towa-guest-agent --save-restore` を動かす。これはサンドボックスの中のソケットで PID 1 のエージェントに伝え、エージェントは checkpoint の前にホストへのソケットとその接続をすべて閉じ（exec のプロセスと出力は残る）、restore のあとで開き直す。checkpoint に失敗したときは、towa-node が同じ合図を送り、届かなくてもエージェントは 60 秒で開き直す。
- exec のプロセスは、接続が切れても動き続ける。towa-guest-agent は exec ごとに ID と出力のバッファを持ち、`attach` で出力の位置を指定して続きを読めるようにする。求めた位置がもうバッファにないときは、残っている最も古い位置から送り、受け手は位置のずれで欠けを知る。PTY セッション（段階 1d）も同じ形にする。
- `ConnectPort` は capability `port.connect` を申告したゲストだけに呼ぶ。申告していないゲストへの `Data.ConnectPort` は、towa-node が待たずに `UNSUPPORTED` で断る。古い towa-node は `UNIMPLEMENTED` を返し、CLI はそれを「ノードがポートを転送できない」と伝える。新しい towa-node は `Hello` の capabilities に `data.port` を申告する。流れの約束は [マシンの中の操作](machine-ops.md#ポートの転送) にある。
- `ListExecs` は capability `exec.list` を申告したゲストだけに呼ぶ。申告していない古い towa-guest-agent（suspend から戻したマシンに残るもの）への `Data.ListExecs` は、towa-node が `UNSUPPORTED` で断る。古い towa-node に `Data.ListExecs` を呼ぶと gRPC の `UNIMPLEMENTED` が返り、CLI と towa-mcp はそれを「ノードが一覧を知らない」と伝える。新しい towa-node は `Hello` の capabilities に `data.exec.list` を申告する。
- towa-guest-agent が報告する版や状態は、セキュリティの判断に使わない（計画のとおり）。capability は、使える機能を決めるためだけに使う。
- 起動の待ち合わせの `Hello` は、マシンのホスト名も渡す（2026-12-15 に追加。capability `hostname`）。宣言の `hostname` があればそれ、なければマシンの ID から作った名前（`towa_node_proto::hostname_from`）である。towa-guest-agent は、init として動いているときだけ、カーネルのホスト名、`/etc/hostname`、`/etc/hosts` の行（`127.0.1.1`、印のコメント付き。前の起動で書いた行と、イメージにあった `127.0.1.1` の行は置き換え、ほかの行は残す。`localhost` の行がなければ足す。どちらのファイルも、一時ファイルに書いてから rename する）を書く。最初の起動だけでなく起動のたびに書くのは、commit した Image のディスクに、元のマシンのファイルが残っているためである。restore、データプレーン、capability を知るための `Hello` はホスト名を空にし、何も変えない。そのため、この変更より前に suspend したマシンは、restore しても次のコールドブートまでホスト名が付かない。gVisor のバンドルの `hostname` は使わない。バンドルが変わると、変更より前の checkpoint を戻せなくなるおそれがあるためで、サンドボックスの中の towa-guest-agent が同じように付ける（サンドボックスは自分の UTS 名前空間と CAP_SYS_ADMIN を持つ）。書けなかったときは、コンソールに記録して起動を続ける。capability を申告しない古い towa-guest-agent は、ホスト名を無視する。
- 宣言の `hostname` は、`towa_node_proto::hostname_ok`（`a-z`、`0-9`、`-` の一つのラベル、63 文字まで、`-` で始まらず終わらない）を満たさなければ `INVALID_SPEC` で断る。ノードは capability `machine.hostname` を申告する。申告しない古いノードは欄を知らずに捨てたまま宣言を記録するので、towa-api は、作るときにこの capability を申告しているノードのマシンにだけホスト名を決め、ほかのマシンには送らない。送らないマシンは、ノードの記録した宣言と、towa-api が同じ世代で送り直す宣言が食い違わないよう、あとから決めることもしない。同じ理由で、ホスト名を決めたマシンの宣言は、ノードが古い版に戻ってこの capability を申告しなくなったあいだ送らず、`declaration_error`（`UNSUPPORTED`）にして、ノードが戻るのを待つ。
- `Hello` の応答には、towa-node が渡したマシンの ID と、ゲストのディスクに記録された前回のマシンの ID の両方を含める。違えば、towa-guest-agent は「このマシンの最初の起動」として machine-id などを作り直す（[ADR 4](../adr/0004-images.md)）。

## 互換の約束と、その試験

- protobuf のフィールドは消さず、番号を再利用しない。互換を壊す変更は CI でスキーマの比較（`buf breaking` など）にかけて止める。
- 版は protobuf のパッケージ名（`towa.node.v1`、`towa.guest.v1`）で表す。gRPC は呼び出しごとに独立していて、「接続の最初に版を決める」ことを強制できないためである。互換を壊す変更は `v2` のサービスとして並べて出し、古い相手がいるあいだは両方を待ち受ける。towa-guest-agent は initramfs に入るので、古いマシンの中には古い版だけを話すものが残り、towa-node は対応する版のサービスを順に試す。
- `Hello` は版を交渉せず、相手の capability と、ノードなら runtime class と容量を知るためだけに使う。
- 最初のリリースまで、towa-api は同じ版の towa-node だけを認める（2026-12-22 に決定、未実装）。そのときは、上の決まりの例外として `Hello` の版を照合に使う。今の `node_version` は crate の版で、ビルドの違いを区別できないので、照合に使う値を先に決める。ゲストのプロトコルの互換の約束は変えない。
- capability は文字列の集まりにし、知らない capability は無視する。

契約の試験は、少なくとも次を CI で確かめる。

- `v1` の中で互換を壊していないこと（`buf breaking`。`scripts/proto-check.sh <比べる git の ref>` で回せる）。
- 古い towa-guest-agent（前の版のバイナリ）と新しい towa-node の組み合わせで、マシンを起動して exec できること（`TOWA_OLD_AGENT_REF=<git の ref> scripts/fc-test.sh`）。suspend から戻したマシンは古い towa-guest-agent を抱え続けるので、この組み合わせは普通に起きる。
- ノードのプロトコルの宣言の冪等性（同じ世代の送り直し、古い世代の拒否）と、`GetState` からの取り直し。

ランタイムの適合試験は、ノードのプロトコルだけを使って書き、runtime class を引数にする。
段階 1a では Firecracker で、段階 1b では gVisor でも、同じ試験を通す。

## 決めること

次のことは決めた。

- gRPC と tonic で、宣言的なノードのプロトコルにする。インターフェースは `proto/` の案で進める。
- 版はパッケージ名で表す。
- tombstone は towa-api の `ForgetMachine` で捨てる。
- Image の ID は towa-api が決める。digest から決めると、同じ中身の取り込みが一つにまとまる代わりに、タグや commit の系譜（ADR 4）を ID で区別できなくなる。同じ中身のブロックは、ID を分けたまま、ノードの中で分け合う（2026-12-12）。

KVM が要る試験は、当面は手元から sagit で回す。CI は GitHub Actions にする予定で、作るのは後にする（2026-12-09）。
