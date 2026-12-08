# ノードとのプロトコルと、ゲストとのプロトコル

段階 1a で towa-node を書き始める前に、towa-node が守る二つの契約を決める。

- **ノードのプロトコル**：towa-api（段階 1a では試験用のクライアント）と towa-node のあいだ。
- **ゲストのプロトコル**：towa-node と towa-guest-agent のあいだ。

どちらも、計画で決めたとおり、自己記述の形式で別のクレートに定義し、接続の最初に版と capability を交換する（[計画](../plan.md#構成)、[教訓 11](../lessons-from-chloe.md#11-controller-と-node-のプロトコルが内部構造体の共有)、[教訓 12](../lessons-from-chloe.md#12-ゲストとのプロトコルの版が働いていない)）。

## 形式と通信路

どちらも protobuf で定義し、gRPC（Rust では tonic）で話す。

- ノードのプロトコルは、mTLS の上の gRPC にする。towa-node が待ち受け、towa-api が接続する。towa-node から towa-api への登録（段階 1c）は、別の小さな呼び出しにする。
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

```proto
service Node {
  rpc Hello(HelloRequest) returns (HelloResponse);          // 版、capability、指紋
  rpc PutMachine(PutMachineRequest) returns (PutMachineResponse);   // 宣言。冪等
  rpc ListMachines(ListMachinesRequest) returns (ListMachinesResponse); // 全体の取り直し
  rpc WatchMachines(WatchRequest) returns (stream MachineStatus);   // 報告の流れ
  rpc StartOperation(StartOperationRequest) returns (Operation);    // 状態でない行為
  rpc WatchOperations(WatchRequest) returns (stream Operation);
}

message MachineSpec {
  string id = 1;                 // towa-api の不透明な ID
  uint64 generation = 2;         // 宣言のたびに増える
  DesiredState desired = 3;      // RUNNING, STOPPED, SUSPENDED, DELETED
  string runtime_class = 4;      // 不透明な名前。Hello で申告されたものから選ぶ
  Resources resources = 5;       // vCPU、メモリ、ディスクの大きさ
  string image_id = 6;           // ノードが持つ Image
  repeated VolumeAttachment volumes = 7;
  NetworkSpec network = 8;       // egress の身元。段階 1a では「外への通信なし」
}

message MachineStatus {
  string id = 1;
  uint64 observed_generation = 2;   // どの宣言まで寄せ終えたか
  Phase phase = 3;                  // CREATING, RUNNING, STOPPED, SUSPENDED, DELETED, FAILED
  repeated Condition conditions = 4; // 「ゲストが応答した」「ネットワークの遮断を確かめた」など
  Error error = 5;                  // 寄せられなかった理由（種類つき）
}
```

- `PutMachine` は、同じ `id` と `generation` で何度送っても同じ結果になる。古い `generation` の宣言は、種類つきの誤り（`STALE_GENERATION`）で断る。
- 宣言を受け付けたことと、寄せ終えたことは別である。`PutMachine` はすぐに返り、寄せ終えたかは `WatchMachines` の `observed_generation` で分かる。
- towa-node は宣言を自分の永続的な状態に書いてから返す。towa-node を再起動しても、宣言を失わない。
- towa-api と towa-node の接続が切れたら、towa-api は `ListMachines` で全体を取り直してから `WatchMachines` を張り直す。報告の流れに取りこぼしがあっても、全体の取り直しで回復する。

### 状態でない行為は操作にする

Checkpoint の作成、フォーク、Image の取り込み、commit は、ADR 3 のとおり操作として扱う。
操作は、towa-api が決めた ID（冪等キーを兼ねる）と種類と引数を持ち、`StartOperation` を同じ ID で送り直しても二重に行わない。
進み具合と結果は `WatchOperations` で報告する。

### マシンの中の操作はデータプレーンに分ける

exec、PTY セッション、ファイル、ポートの転送は、マシンの状態の宣言とは別の gRPC のサービス（`Data`）にする。
上位層は、towa-api が発行した短い期限のトークンで、このサービスに直接つなぐ（計画の「データプレーンの入口」）。
段階 1a では、試験用のクライアントが exec だけを使う。

### ノードの実装の詳細を出さない

メッセージには、Firecracker、gVisor、dm-thin、jailer、netns の言葉を出さない。

- ランタイムは、`Hello` で申告された不透明な `runtime_class` の名前と capability の集まりで表す。gVisor は段階 1b でこの名前の一つとして加わる。
- ディスクは `image_id` と Volume の ID で表し、thin のボリュームの番号は出さない。スナップショットと複製の速さは、ストレージの capability として申告する（[ADR 1](../adr/0001-disk-model.md)）。
- ノードの上のアドレス（`10.77.x.y`）も出さない。egress の身元は `NetworkSpec` の中の不透明な値で表し、kanata のクライアントとの対応は towa-node が持つ。

### 誤りの種類

誤りは、gRPC の状態の符号に加えて、towa の誤りの種類を持つ。

| 種類 | 意味 |
| --- | --- |
| `ALREADY_EXISTS` | 同じ ID で、中身の違う宣言や操作が来た |
| `STALE_GENERATION` | すでに受け付けたものより古い世代の宣言 |
| `UNSUPPORTED` | 申告していない runtime class や capability を使う宣言 |
| `NO_CAPACITY` | メモリ、ディスク、アドレスが足りない |
| `IMAGE_NOT_FOUND` | ノードが持っていない Image |
| `POOL_UNHEALTHY` | ストレージが読み込み専用になっているなど、ノードが新しい仕事を受けられない |
| `GUEST_UNREACHABLE` | ゲストが応答しない（報告の `conditions` にも出す） |

## ゲストのプロトコル

```proto
service Guest {
  rpc Hello(GuestHello) returns (GuestHelloResponse);   // 版、capability、マシンの ID
  rpc Configure(GuestConfig) returns (ConfigureResult); // ネットワーク、時刻、名前解決、CA など
  rpc Exec(stream ExecInput) returns (stream ExecOutput);
  rpc AttachExec(AttachRequest) returns (stream ExecOutput); // 切断のあとの続き
  rpc NotifyRestored(Restored) returns (Ack);           // restore のフック
}
```

- 接続はいつ切れてもよいものとして扱う。Firecracker は restore のときに vsock の接続をすべて閉じ、ゲストの待ち受けだけが残る（Firecracker の文書の「Vsock device reset」）。towa-node は restore のたびにつなぎ直し、`Hello` からやり直す。
- exec のプロセスは、接続が切れても動き続ける。towa-guest-agent は exec ごとに ID と出力のバッファを持ち、`AttachExec` で出力の位置を指定して続きを読めるようにする。PTY セッション（段階 1d）も同じ形にする。
- towa-guest-agent が報告する版や状態は、セキュリティの判断に使わない（計画のとおり）。capability は、使える機能を決めるためだけに使う。
- `Hello` の応答には、towa-node が渡したマシンの ID と、ゲストのディスクに記録された前回のマシンの ID の両方を含める。違えば、towa-guest-agent は「このマシンの最初の起動」として machine-id などを作り直す（[ADR 4](../adr/0004-images.md)）。

## 互換の約束と、その試験

- protobuf のフィールドは消さず、番号を再利用しない。互換を壊す変更は CI でスキーマの比較（`buf breaking` など）にかけて止める。
- 接続の最初の `Hello` で、双方が対応するプロトコルの版の範囲を出し合い、重なる最大の版を使う。重ならなければ、種類つきの誤りで断る。
- capability は文字列の集まりにし、知らない capability は無視する。

契約の試験は、少なくとも次を CI で確かめる。

- `Hello` の版の交渉（重なる場合、重ならない場合）。
- 古い towa-guest-agent（前の版のバイナリ）と新しい towa-node の組み合わせで、マシンを起動して exec できること。suspend から戻したマシンは古い towa-guest-agent を抱え続けるので、この組み合わせは普通に起きる。
- ノードのプロトコルの宣言の冪等性（同じ世代の送り直し、古い世代の拒否）と、`ListMachines` での取り直し。

ランタイムの適合試験は、ノードのプロトコルだけを使って書き、runtime class を引数にする。
段階 1a では Firecracker で、段階 1b では gVisor でも、同じ試験を通す。

## 決めること

- 上の二つ（gRPC と tonic、宣言的なノードのプロトコル）を、この形で進めてよいか。
