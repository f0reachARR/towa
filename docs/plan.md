# towa 計画

towa は、エージェント基盤のインフラ部分である。
人と AI の両方に、隔離されたマシン（Firecracker の microVM や gVisor のサンドボックス）を API で貸し出す。
Slack や Web からエージェントを呼ぶ仕組み、コーディングエージェントを動かす仕組み、AI がマシンを操作する仕組みは、どれも towa の API の上に作る。
towa 自身はエージェントの段取り（どのエージェントに何をさせるか）を持たない。

関連する文書は次のとおりである。

- [chloe からの教訓](lessons-from-chloe.md)：この計画の前提になっている、先行プロジェクトの設計上の失敗。
- [ADR 1：ディスクのモデル](adr/0001-disk-model.md)
- [ADR 2：egress の身元と kanata の管理](adr/0002-egress-identity.md)
- [ADR 3：望む状態と操作](adr/0003-state-and-operations.md)
- [ADR 4：環境構築済みのディスク（Image）](adr/0004-images.md)
- [ADR 5：誰のために動いているかを egress に反映すること](adr/0005-principal-egress.md)
- [egress の設定がマシンにどう効くか](design/egress-config.md)
- [段階 0 の PoC の記録](design/poc/README.md)
- [設計のレビューと判断（2026-12-22）](review/2026-12-22-design-review.md)
- [ノードの容量の数え方](design/capacity.md)
- [Kubernetes に載せる方法（案）](design/kubernetes.md)

## 責務の線引き

| towa が持つ | 上位層が持つ |
| --- | --- |
| マシンの作成、起動、停止、suspend、復元、フォーク、削除 | どのエージェントに何をさせるかの判断、会話、プロンプト |
| マシン内の操作（exec、PTY セッション、ファイル、ポート） | SSH の入口、Slack のボット、Web のチャット画面 |
| egress とシークレットの設定と、その権限（実際の処理は kanata） | 人への質問や承認依頼を、どこにどう出すか |
| 呼び出し元の認証と権限（人、サービス、AI） | エージェントの作業が終わったかの判定 |
| イベントの記録と配信（状態の変化、egress の拒否など） | 作業の再試行、ワークフロー |
| API と、その薄い変換としての MCP | |

API が唯一の正である。
MCP の変換は towa のリポジトリに置くが、制御プレーンの外の別のプロセスとして作り、API だけを呼ぶ。
SSH は上位層の一つのアプリとして、同じ API の PTY セッションを使って作る。

人の承認について、towa は通信を途中で止めて待つ仕組みを持たない。
人の返事は分単位で届くが、HTTP クライアントのタイムアウトは秒単位なので、待つ形は成り立たないためである。
代わりに、次の流れを作るためのプリミティブを提供する。

1. kanata が通信を拒否し、towa が拒否をイベントとして記録する（towa-api が towa-node を通して kanata のカーソルつきの拒否のイベントを読み、読んだ位置は towa-api が持つ。[ADR 2](adr/0002-egress-identity.md)）。拒否の応答には、kanata の profile の `hint` で「承認を依頼できる」ことを書ける。
2. 上位層がイベントを受けて、人に承認を求める。
3. 承認されたら、上位層が towa の API で期限つきの許可を与える。towa は allow だけを持つ ruleset を、そのマシンの kanata のクライアントの追加の ruleset として配り、期限が来たら towa-node が外す（kanata の ruleset 自体は期限を持たない）。
4. エージェントが再試行する。

これは今の kanata の機能だけで作れる。

## 決めたこと

- **sandstorm は中核に使わない**：理由は次のとおりである。
  - メモリが足りないと、ノードが自分で使われていないサンドボックスを追い出す（sandstorm の ADR 0009）。これは Lease の意味と両立しない。
  - アイドルのポリシーが全体で一つで、マシンごとに持てない。
  - API のトークンが一つで、テナントを表せない。
  - 独自の DB を持つ制御プレーンなので、上に towa を重ねると、状態の持ち主が二か所になる（[教訓 2](lessons-from-chloe.md#2-状態の持ち主が三か所に割れている)）。
  - egress が宛先アドレスの nftables で、kanata とは別のモデルである。

  sandstorm を実行環境の一つとして後から足すことも考えない。足すと、配置と追い出しの仕組みが二重になる。
  一方で、ノードの部分のコードは参考にし、towa-node に取り込んでよい（下の「sandstorm から取り込むもの」）。
- **towa のライセンスは Apache-2.0**：sandstorm と同じなので、ノードのコードをそのまま取り込める。
- **実行環境は Firecracker と gVisor**：二つを段階 1 から実装し、二つの実物で interface を確かめる。スナップショットをランタイムのあいだで使い回すことは考えない。AWS Lambda のようなマネージド環境は、今は扱わない（末尾の「今は扱わないこと」）。
- **ディスクは CoW の層で持つ**：dm-thin などのドライバーをノードに入れてよい（[ADR 1](adr/0001-disk-model.md)）。
- **egress とシークレットは kanata に任せ、設定は towa が正を持って配る**：マシンのアドレスはノードどうしで重なりうるので、kanata はノードごとに置き、towa が各ノードの kanata の設定を調停する（[ADR 2](adr/0002-egress-identity.md)）。
- **スナップショットからの復元は目標に含める**：実行中のマシンを suspend にし、プロセスと egress の身元を保ったまま戻す。
- **ゲストのカーネルは towa で設定を持つ**：Firecracker の CI のカーネルには、iptables の `raw` テーブル、nf_tables、Landlock がない。マシンの中の Docker と、Claude Code や Codex が自分の中で使うサンドボックス（Landlock）のために、chloe で使っていたカーネルの設定（`chloe/images/guest/kernel/chloe.config`）を出発点にして、段階 1a から towa でビルドする。
- **環境構築済みのディスクを Image として使い回す**：OCI イメージからの取り込み、`docker export` の tar からの取り込み、stopped のマシンからの commit で作る。ビルドの書式は Dockerfile で、ビルド用のマシンの中の Docker でビルドし、`docker export` で取り込む。ビルダーは API だけを呼ぶ別の部品にする（[ADR 4](adr/0004-images.md)）。
- **ポートの転送は、towa-guest-agent がマシンの中のループバックにつないで中継する**（2026-12-12 に決定。未決事項から移した）：開発用サーバーはマシンの中の `127.0.0.1` で待ち受けることが多いので、ホストからの DNAT ではなく、towa-guest-agent が `127.0.0.1:<port>` につなぎ、データプレーンの `ConnectPort` で中継する。発行には新しい scope `machines:port`（`machines:exec` はこれを含む）が要り、上位層のプレビューの入口に、コマンドを動かせないトークンを持たせられる。ブラウザに公開するときの HTTPS、サブドメインの分離、Cookie の扱いは上位層の責務とする（[マシンの中の操作](design/machine-ops.md#ポートの転送)）。
- **マシンは egress の Principal（誰のために動くか）を持つ**：Principal の資格情報（Credential）をマシンに明示的に結びつけ、towa が kanata のクライアントの設定に組み立てる。方針に固定の層は作らない（[ADR 5](adr/0005-principal-egress.md)）。

## 構成

```text
 上位層（別リポジトリ）: SSH の入口、Slack ボット、Web、エージェントのオーケストレーション
        │ HTTPS（スコープつきトークン）            │ 端末、exec の出力、ポート
        ▼                                          │ （短い期限のトークン）
 ┌─────────────────────── towa ───────────────────┼──────────────┐
 │ towa-api（制御プレーン）                        │              │
 │   認証と権限、望む状態、操作、Lease、           │              │
 │   イベント、kanata の設定の正、DB               │              │
 │      │ mTLS（ノードのプロトコル）               │              │
 │ towa-mcp（API の MCP 変換。API だけを呼ぶ）     │              │
 │ towa-build（Image のビルダー。API だけを呼ぶ）  │              │
 │ towa-broker（kanata の secret source。段階 2）  │              │
 └──────┼─────────────────────────────────────────┼──────────────┘
        ▼                                          ▼
 ノード
   towa-node: 制御（VMM、ネットワーク、CoW のディスク、引き取り）
              データプレーンの入口（端末、exec のストリーム、ポートの転送）
   kanata: ノードに一つ。設定の正は towa-api。towa-node がローカルのソケットで適用する
   マシン: Firecracker VM か gVisor のサンドボックス（中に towa-guest-agent）
```

towa を構成する部品は次のとおりである。

- **towa-api**：制御プレーン。望む状態と操作を DB に持ち、ノードの報告と突き合わせる制御ループを回す（[ADR 3](adr/0003-state-and-operations.md)）。アイドルでの suspend などの期限も DB に持ち、プロセスのタイマーには頼らない。kanata の設定の正もここに持つ。
- **towa-node**：ノードのデーモン。VMM の API ソケットを直接握り、マシンごとの状態機械を Rust で持つ（起動をシェルスクリプトに任せない）。Firecracker と gVisor を同じデーモンが扱い、どちらを使うかはマシンのランタイムクラスで決める。運用者が宛先を towa-api に登録し、towa-api の側からつなぐ。towa-node は容量と状態を報告する。ノードを towa-api と別のホストに置く段階で、ノードの側からつなぐ形に替える（段階 4。2026-12-22 に決定）。VM は towa-node の子にせず、再起動のあとは引き取る。
- **データプレーンの入口**：towa-node の中の、端末、exec のストリーム、ポートの転送の入口。上位層は towa-api が発行した短い期限のトークンで、ここに直接つなぐ。こうすると、towa-api を再起動しても端末は切れない。
- **towa-guest-agent**：マシンの中で、exec、PTY セッション、ファイル、時刻合わせ、プレースホルダーの読み込み（kanata の `proxy.internal` から）を担う。PTY セッションの実体（PTY と出力のバッファ）はここが持ち、出力の位置を指定して再開できるようにする。Image に焼き込まず、Firecracker では initramfs、gVisor では版ごとの不変のパスの bind mount で渡す。towa-node とは vsock か Unix ソケットで話す。プレースホルダー、CA のバンドル、ファイルの形のプレースホルダーは `/run` の下に用意する（[ADR 4](adr/0004-images.md)）。
- **towa-build**：ビルド用のマシン（Firecracker、Docker 入り）を作り、その中で Dockerfile を `docker build` して `docker export` し、tar を API で取り込んで Image にする。Docker のキャッシュは Project ごとの Volume に置く。
- **towa-broker**：kanata の `grpc` の secret source。問い合わせのたびに、クライアント（マシン）に Credential が結びついているかを確かめて値を返す（段階 2）。

ノードとのプロトコルとゲストとのプロトコルは、どちらも自己記述の形式（protobuf など）で別のクレートに定義し、接続の最初に版と capability を交換する。
誤りには種類を持たせる（「すでに動いている」「容量がない」「イメージがない」を区別する）。
スナップショットから戻したマシンは古い towa-guest-agent を抱え続けるので、ゲストとの版のずれは普通の状態として扱う。
towa-api と towa-node は、最初のリリースまで同じ版の組み合わせだけを認め、違えば接続を断る（2026-12-22 に決定。照合はまだ作っていない）。
一台の構成では両方を同時に更新でき、機能ごとに古いノードへの対応を作って試験する手間に見合わないためである。
towa-guest-agent はテナントが置き換えられる場所で動くので、ゲストが報告する版や状態をセキュリティの判断に使わない。

差し替えの境界は、towa-api の中のトレイトではなく、ノードのプロトコルに置く。
今の実装はノードを持つ形だけなので、towa-api の中に実装が一つしかないトレイトを作ると、その実装の形に固まってしまう。
ランタイムの違いは towa-node の中に閉じ込め、Firecracker と gVisor の両方に同じ適合テストを通す。

## sandstorm から取り込むもの

sandstorm の `crates/sandstorm-core` のうち、ノードの部分（`src/node/` など）を towa-node の出発点にする。
制御プレーン（`src/master/`、`src/state.rs`）と、ノードが自分で状態を変える仕組みは取り込まない。
towa の決定と合わない部分は、取り込むときに書き換える。

| sandstorm の部分 | 扱い | 理由 |
| --- | --- | --- |
| `node/firecracker.rs` | 一部を抜き出す | 使うのは、VMM の API のクライアントと、スナップショットを再開せずに読み込んでドライブを指し直す手順だけである。大半は jailer を使わず、ホストから `/proc/<pid>/pagemap` の soft-dirty のビットを読んで自前の差分を作る実装で、jailer、Firecracker の Diff、`snapshot-editor`、dm-thin を使う towa とは合わない（[教訓 16](lessons-from-chloe.md#16-ホストの隔離に後回しの穴がある)、[ADR 1](adr/0001-disk-model.md)） |
| `node/backend.rs`、`node/bundle.rs` | 取り込んで書き換える | runsc の OCI の spec を node 側で作り、Template に安全に関わる部分を持たせない設計を使う。Volume とディスクを dm-thin に替える |
| `node/runtime.rs` の checkpoint と restore | 一部を取り込む | runsc の checkpoint と restore の手順と測定。`cgroup.procs` を読んで、凍結したコンテナで `runsc list` が止まる罠を避ける観測の仕方も使う。tier の段階（hot、frozen など）は持ち込まない |
| `node/net.rs` | 取り込んで書き換える | netns ごとの隔離と固定のゲストのアドレス。kanata の横取りを妨げる INPUT の規則と、宛先アドレスでの egress の規則は外す（[ADR 2](adr/0002-egress-identity.md)） |
| `node/images.rs` | 取り込んで書き換える | Docker なしでレジストリから取り込み、ext4 を作る。`docker export` の tar の取り込みにも使う。プライベートなレジストリに対応しておらず、展開のときに拡張属性（ファイルの capability）を落とすので、その二つを足す（[ADR 4](adr/0004-images.md)） |
| `node/host.rs`、`node/runtime.rs` の指紋 | 取り込んで書き換える | ホストの能力の調べ方と、復元できるノードを絞る指紋。sandstorm は一つのノードに一つのバックエンドを前提に指紋をノードごとに持つが、towa はランタイムクラスごとに持ち、Firecracker の指紋にはゲストのカーネルのハッシュも含める。ARM64 では `/proc/cpuinfo` のキーが `flags` ではなく `Features` になる |
| `identity.rs` の master と node のあいだの mTLS | 参考にする | towa-api と towa-node のあいだの認証に近い |
| `node/tags.rs`、`node/wake.rs` | 段階 3 と 4 で参考にする | スナップショットをノードのあいだで運ぶこと、外からの接続でマシンを起こすこと |
| `node/mod.rs` の追い出し（`evict_one`）、tier の自動の遷移 | 取り込まない | ノードが自分でマシンを追い出す仕組みは、Lease と両立しない |
| `node/reclaim.rs` | 段階 1 のあとで検討する | 動いているマシンの使われていないページを、メモリの圧力を見ながら回収する。マシンの状態は変えないので Lease とは衝突しないが、Firecracker で効くかは確かめていない |
| `master/`、`state.rs`、E2B 互換の API | 取り込まない | 状態の持ち主が二か所になる |
| ゲストのエージェント（Python） | 取り込まない | towa-guest-agent は版と capability を交換するプロトコルを持つ別物にする |

取り込むときは、ファイルごとに元のコミット（取り込みの最初は `f9b5a4f`、2026-12-04）を記録し、変更したことを書き添える。
sandstorm の `NOTICE` の内容は towa の `NOTICE` に引き継ぐ。
取り込んだあとは towa のコードとして持ち、sandstorm の upstream の変更には追従しない。

## 中核の概念

| 概念 | 意味 |
| --- | --- |
| Principal | 呼び出し元。人、サービス、AI エージェントを区別せず、スコープつきのトークンで表す。外部の IdP（GitHub、Slack、OIDC）との対応づけは Principal の属性であり、所有の単位ではない |
| Token | Principal が持つ資格情報。Project、マシン、操作、期限で範囲を狭めて発行できる。誰の代わりに動くか（委任の元）を持ち、監査に残す |
| Project | 所有、権限、割り当て量の単位。マシン、Image、Template、Volume、Checkpoint、Credential、egress の資源は Project に属する（個人の Credential は Principal に属する） |
| Image | 変更しないディスクの内容。CoW の元になる。OCI イメージからの取り込み、マシンからの commit、ビルドで作る。親と出どころを記録し、タグは付け替えられる別名にする |
| Template | Image（または Checkpoint）、ランタイムクラス、既定の大きさ |
| Machine | 一台のマシン。望む状態と世代を持つ。egress の身元（kanata に見せるアドレス）と egress の Principal を削除まで保持する |
| Credential | Principal か Project が持つ資格情報への参照。値は secret source にあり、使える ruleset の slot を登録のときに決める。マシンに明示的に結びつける |
| Volume | CoW のディスク。一度に一台のマシンにだけつなぐ |
| Checkpoint | 利用者に見える不変のスナップショット。フォークとマシンの作成の元になる。子が参照しているあいだは消せない |
| Operation | Checkpoint の作成、フォークなどの長い操作。冪等キーと取り消しを持つ |
| Session | マシン内の PTY セッション。複数のクライアントが接続でき、切断してもセッションは残る |
| Lease | 「このマシンを使っている」という宣言。期限つき。接続中のセッションと実行中の exec は暗黙の Lease として数える |
| Event | 状態の変化、操作の完了、egress の拒否など。連番つきで DB に書き、カーソルで読み直せる。SSE か Webhook で配信する。監査ログはこの写しにする |

資源はすべて不透明な ID を主キーにし、人が読む名前は別名として扱う。
振る舞いを決める設定（既定の大きさ、アイドルのポリシー、割り当て量など）もすべて API の資源にし、値には出どころ（既定、継承、明示）を添えて返す。
ファイルに置く設定は、起動に要るもの（待ち受け、DB、鍵）だけにする。

マシンの寿命は次のとおりである。

```text
creating ─> running ─> suspended ─> running（復元）
               │  │        │
               │  └─> stopped（ディスクだけ残る）
               └───────────┴─> deleted
```

どの遷移も API で明示的に要求できる。
自動の遷移（Lease がすべて切れたあとのアイドルでの suspend、期限切れでの削除）はポリシーとして設定し、遷移のたびにイベントを出す。
Lease が止めるのは自動の遷移だけで、明示の遷移は権限があれば行える。

### 権限

kanata の管理 API には呼び出し元ごとの権限がないので、towa の権限モデルが egress についても唯一の認可の層になる（[ADR 2](adr/0002-egress-identity.md)）。

- マシンを操作するスコープと、egress の資源を書くスコープを分ける。egress の中でも、ruleset を書く権限と、シークレットを profile に割り当てる権限を分ける。
- シークレットが届く宛先が増える変更（kanata の `reach_growth` が空でないもの）には、確認を求める。
- egress の Principal の Credential を持つマシンは、その Principal と委任を受けたトークンだけが操作できる。ほかの Principal に使わせるには明示的に共有する（[ADR 5](adr/0005-principal-egress.md)）。
- マシンの中の AI が towa の API を呼ぶ場合は、towa のトークンを kanata のシークレットにしてプレースホルダーで渡す。本物のトークンはゲストに入らない。

### 割り当て量

AI の呼び出し元が Lease を更新し続けたりマシンを作り続けたりすると、費用が際限なく増える。
Project ごとに、マシンの数、メモリ、ディスク（Image を含む）、Checkpoint と suspend のイメージの容量、Lease の最長期間に上限を設ける。
段階 3 で作る（2026-12-17 に決めた）。作る前に、docs/design/ に案を書く。

## ランタイムの能力

ランタイムは、必須の操作と、能力（capability）として申告する任意の操作を持つ。
API は能力を見て、使えない操作を明示的に拒否する（黙って別の動作に置き換えない）。
ネットワークの方針とシークレットは、ランタイムの能力に含めない（ランタイムはネットワークの身元を用意するだけで、方針は kanata が持つ）。

| 操作、能力 | Firecracker | gVisor |
| --- | --- | --- |
| 作成、削除、状態の取得（必須） | ○ | ○ |
| exec（必須） | ○ | ○ |
| PTY セッション | ○ | ○ |
| suspend と復元 | ○ | ○（`runsc checkpoint` と `restore`。動いているマシンの Checkpoint は `--leave-running`） |
| フォーク | ○ | ○ |
| Volume | ○（ブロックデバイス） | ○（ホストでマウントしたディレクトリ） |
| 外から届くポート | ○ | ○ |
| VM の中の Docker | ○ | △ |
| egress の身元 | 送信元アドレス（マシンごと） | 送信元アドレス（マシンごと） |

## スナップショットの設計

chloe の PoC（段階 7）で、Firecracker の Full スナップショットから戻せること、プロセスが同じ PID で動き続けることは確認済みである。
ディスクの扱いは [ADR 1](adr/0001-disk-model.md)、egress の身元の扱いは [ADR 2](adr/0002-egress-identity.md) で決める。
そのほかは、sandstorm の Firecracker 実装（ADR 0011）を参考に次のようにする。

- netns ごとにゲストのアドレスと tap の MAC を固定し、ノード側のアドレスとの対応は NAT で取る。そうすれば、スナップショットをどの netns に戻してもネットワークの設定が正しい。
- 復元では、`snapshot/load` を再開せずに読み込み、ドライブを指し直してから再開する（sandstorm と同じ手順。towa では jailer の chroot の中のパスと、復元先の thin のボリュームに合わせるために要る）。
- 復元の直後に、towa-guest-agent でゲストの時刻を合わせる。
- Firecracker の `/entropy`（virtio-rng）を有効にする。VMGenID は Firecracker が常に有効にしていて、restore のときにゲストのカーネルの乱数を作り直させる。
- フォークと Checkpoint から作ったマシンは、ユーザー空間の乱数の状態（OpenSSL、Python の random など）を親と共有する。towa からは作り直せないので、仕様として上位層に示し、towa-guest-agent の restore のフックで知らせる（[ADR 4](adr/0004-images.md)）。同じマシンの suspend と restore では、この問題は起きない。
- 差分のスナップショットを使い、メモリと同じ大きさのファイルがマシンごとに積み上がるのを抑える。
- スナップショットは一時的な名前で書き、書き終えてから名前を変える。

### 互換と配置

sandstorm は、ランタイムの版の差や CPU の機能の差で実際に復元に失敗し、ホストのカーネル、CPU、エンジンの版から指紋を計算して配置に使うようになった（sandstorm の ADR 0006）。
gVisor のファイルシステムのスナップショットも、作った runsc と同じバイナリでしか戻せない。

- suspend のイメージと Checkpoint に、ランタイムクラス、ランタイムの版、ホストのカーネル、CPU の機能（Firecracker ではゲストのカーネルのハッシュも）から計算した指紋を記録し、戻せるノードを指紋で絞る。指紋はノードごとではなく、ノードの上のランタイムクラスごとに持つ。
- 復元には方針を持たせる。「必ず戻す（戻せなければ失敗にする）」と「コールドブートを許す」のどちらかで、コールドブートになったときはイベントを出す。黙ってコールドブートすると、保つと約束したプロセスを失うためである。
- ノードの VMM や runsc を上げるときは、古い版を並べて残すか、上げる前に suspended のマシンを戻して止めるかの手順を決める（未決事項）。
- 最初の版では、suspend のイメージはノードを越えない。ノードを越えるのは Checkpoint だけにする。

### 容量

towa は sandstorm のような自動の追い出しを持たないので、ノードが running のマシンで埋まると、そこで眠っているマシンを戻せなくなる。

- 復元の受け付けを制御し、一度に戻す数を絞る（sandstorm は絞らずにノードを長時間メモリ不足にした。ADR 0009）。
- suspended のマシンを戻すためのメモリは予約しない。空きがなければ復元を待たせ、待っていることをイベントで知らせる（2026-12-22 に決定）。
- vCPU は、ノードの設定の倍率まで超過して割り当ててよい。メモリの超過は認めない（2026-12-22 に決定）。
- vCPU とメモリは、動いているか、動かそうとしているマシンの分だけを数える。待っているマシンは頼まれた順に並べ、追い越しは認めない（[容量の数え方](design/capacity.md)）。
- dm-thin の pool の空きを監視し、データかメタデータの残りが 10%（設定で変えられる）を下回ったら、新しい作成、Image の取り込みと commit、suspend を断る（[ADR 1](adr/0001-disk-model.md)）。

## 段階

### 段階 0：前提の確認（PoC）

設計の前提を崩しうる点を、使い捨てのスクリプトで一台のホストで確かめる。手順と合格の基準は [PoC の手順書](design/poc/README.md) に定める。

1. Firecracker：thin のボリュームを使った suspend と restore。jailer と cgroup の上限の中で、ドライブを指し直してから再開できること。プロセス、時刻、外への通信が戻ること。
2. Firecracker：差分のスナップショットが、読み込んだあとに書いたページだけを含むこと。
3. gVisor：rootfs と overlay の上の層を thin のボリュームに置いたまま、checkpoint と restore でファイルの内容とプロセスが保たれること。
4. Firecracker と gVisor を同じノードで同時に動かせること。
5. フォークを同時にいくつか行えること。Volume をつないだ状態での suspend とフォーク。
6. kanata：起動したあとに増えた tap や veth からの通信が横取りされ、遮断されること。suspend と restore のあとも同じクライアントとして扱われ、TLS が通ること。クライアントを作り直したあと、`POST /v1/placeholders` で値を引き継げること。
7. 同時にたくさん restore したときのノードの振る舞い。
8. Image：同じ ext4 の Image から Firecracker と gVisor の両方を起動できること。子が残っているあいだに親の thin のボリュームを消せること。commit を数十段重ねても読み書きが遅くならないこと。commit した Image から作ったマシンが、元のマシンのプレースホルダーと machine-id を持たないこと。
9. kanata：動いているクライアントの `secrets` を変えたとき、プレースホルダーと接続がどうなるか。

結果は `docs/design/poc/` に記録し、ADR 1、2、4、5 を確定する。

### 段階 1：一台のノードでエージェントを動かす

一台のノードで、エージェントを実際に動かせるところまでを作る。
次の小さな段階に分け、それぞれの完了条件を満たしてから次に進む。
egress の段階（1e）を suspend の段階（1f）より前に置くのは、suspend の完了条件に egress の身元が含まれるためである。

#### 1a：towa-node と Firecracker

- ノードのプロトコルと、それを直接呼ぶテスト用のクライアント（towa-api はまだ作らない）。
- sandstorm のノードの部分を取り込み、dm-thin と towa のプロトコルに合わせて書き換える。
- OCI イメージから Image を取り込み、dm-thin の上に置く。
- マシンの作成、exec、停止、削除。towa-guest-agent の exec。
- ゲストのカーネル（chloe の設定から）のビルドと、towa-guest-agent を入れた initramfs。towa-node との vsock の通信路。
- 完了条件：Firecracker を jailer と cgroup の上限つきで動かすこと。ネットワークの遮断を起動のたびに検証すること。必須の操作の適合テストとプロトコルの契約テストを CI で回すこと。

#### 1b：gVisor

- 同じ towa-node で gVisor を扱う（`overlay2=none`、版ごとの bind mount の towa-guest-agent、Unix ソケットの通信路）。`overlay2=none` と既定の設定の速さを比べる。
- 完了条件：1a の適合テストが gVisor でも通ること。二つのランタイムのマシンを同じノードで同時に動かせること。

#### 1c：towa-api の骨格

- Principal とトークン（委任と範囲の絞り込みを含む）、Project、Template、Machine の望む状態、冪等キーつきの Operation、制御ループ、Event（SSE とカーソル）、最小の CLI。
- 完了条件：towa-node と towa-api をそれぞれ再起動してもマシンが止まらず、状態が望む状態に収束すること。同じ冪等キーで操作を送り直しても、二重に実行されないこと。

#### 1d：マシンの中の操作

- PTY セッション（出力の位置を指定した再開）、ファイル、データプレーンの入口と短い期限のトークン、Lease。
- 完了条件：towa-api を再起動しても端末が切れないこと。切断したあと、続きの出力から再開できること。

#### 1e：egress

- ノードごとの kanata、設定の全体の配布と調停（towa-node がローカルのソケットで `PUT /v1/config`）、マシンに固定した身元、egress の権限と `reach_growth` の確認、拒否のイベント（kanata のカーソルつきのイベント）、マシンのアドレスの範囲を kanata の「自分の範囲」として宣言すること、フォークでの fake-ip の移しかえ、期限つきの許可を towa-node が外すこと。
- egress の Principal と、secret source を参照する Credential の結びつけ（broker は段階 2）。
- 完了条件：許していない宛先が遮断され、拒否がイベントとして読めること。プレースホルダーが本物の値に置き換わり、本物の値がゲストに入らないこと。Credential を取り消すと、次の調停で置き換えが止まること。

#### 1f：suspend と復元

- 同じノードでの suspend と復元（二つのランタイム）、Firecracker の差分のスナップショット、時刻合わせ、指紋と復元の方針、復元の受け付けの制御、Lease を見たアイドルでの自動の suspend。
- 完了条件：suspend と復元をまたいで、tmux と開発用サーバーのプロセスが残り、同じプレースホルダーで外への通信が続くこと。suspended のあいだに towa-node を再起動しても復元できること。

#### 1g：Image の commit

- stopped のマシンからの commit、Image からの Template、タグ、commit で持ち込まないものの扱い。
- 完了条件：commit した Image から作ったマシンが、新しい machine-id と egress の身元で起動し、元のマシンのプレースホルダーを持たないこと。

### 段階 2：上位層とつなぐ

towa-broker と towa-mcp を先に作り、その上に、マシンの中のエージェントが別のマシンを作る仕組みを載せる（[ADR 6](adr/0006-machine-authority-and-broker.md)）。

#### 2a：towa-broker

- kanata の `grpc` の secret source（broker v2 の `Resolve`）。問い合わせのたびに、マシンに Credential が結びついているかを確かめる。値は DB に共通鍵で暗号化して置き、利用者が自分の値を自分の Credential として登録できるようにする（段階 1 では運用者だけが登録する）。
- 完了条件：利用者が登録した値でプレースホルダーが置き換わり、本物の値がゲストに入らないこと。その Credential が結びついていない別のマシンには値が渡らないこと。取り消すと、次の配り直しから置き換えが止まること。

#### 2b：towa-mcp

- AI がマシンを操作するための MCP の変換。Streamable HTTP のサーバーで、自分の権限は持たず、呼び出し元のトークンで towa-api とデータプレーンを使う。ツールは、マシンの作成、一覧、停止、削除、exec、ファイル、commit、Template と Image の一覧。
- 完了条件：MCP クライアントが委任のトークンで、マシンを作り、exec し、ファイルを読み書きし、commit できること。

#### 2c：マシンのトークンと子のマシン

- kanata が注入するマシンのトークン、子を作る方針（`spawn`）、子は親より広げないこと、親を消すと子も消えること、親と子がデータプレーンで話すこと。
- 完了条件：gVisor のマシンの中のエージェントが、別の Template から Firecracker の子を作り、子と話せること（データプレーンはゲストから届かないので、towa-mcp の exec で話す）。親を超える要求は拒否され、トークンはゲストに入らないこと。親を suspend しても子の作業が続き、親を消すと子も消えること。

#### 2d：承認の流れ

- 拒否、イベント、期限つきの許可、再試行の流れ（段階 1e で作った）を、上位層とエージェントが確実に回せるようにする。towa は承認の依頼を資源として持たず、待つことと、誰に尋ねるかは上位層が持つ（2026-12-11 に決めた）。
- 拒否のイベントに、許可で直るか（`grantable`）を載せる。同じマシン、宛先、ポート、理由の拒否は 1 分に一度だけイベントにし、残りは件数にまとめる。許可がノードで効いた時点（`machine.egress_grant_applied`）と期限切れ（`machine.egress_grant_expired`）をイベントにする。towa-mcp に、自分のマシンの拒否と許可を読むツールを足す。
- 完了条件：マシンの中のエージェントが、拒否と、それが許可で直ることを towa-mcp で知り、上位層が許可すると、効いたことを知って再試行し、通ること。期限が来ると、そのことを知り、ふたたび拒否されること。

#### 2e：Webhook

- Project のイベントを、Project の admin が登録した URL に、Standard Webhooks の形で署名して、順に送る。届くまで送り直し、失敗が続けば止める。内部の宛先には、運用者が許さない限り送らない（[Webhook の設計](design/webhooks.md)）。
- 完了条件：上位層が、拒否と、許可が効いたことを、Webhook で受け取れること。署名を確かめられ、受け手が止まっていても、戻れば順に届くこと。

#### 2f：マシンを操作できる人

- マシンごとの共有の一覧（`shared_with`）。一覧が空なら個人のマシンで、egress の Principal 本人だけが操作でき、本人の Credential を結びつけられる。一覧に Principal か `project` があれば共有のマシンで、結びつけられるのは Project の共有の Credential だけになる。子孫は根のマシンの一覧に従う（[マシンを操作できる人](design/sharing.md)。2026-12-11 に決めた）。
- 完了条件：個人のマシンに、同じ Project の別の人が exec できないこと。個人の Credential を持つマシンの木に人を足そうとすると断られ、Credential を外せば足せること。共有のマシンには、個人の Credential を結びつけられないこと。

#### 2g：GitHub のログイン

- towa-api がマシンの外で GitHub App の device flow を行い、得たトークンを Credential の値として封じて置き、期限の前に towa-api が更新する（[マシンの外でのログイン](design/logins.md)）。マシンの中では、アクセストークンのプレースホルダーを使う。device flow をマシンの中で行うと、本物の `device_code` がゲストに入るため、外で行う（2026-12-11 に決めた）。
- 完了条件：利用者がブラウザでコードを入れるとログインが終わり、マシンの中から本物のトークンを持たずに GitHub の API を使えること。期限が来る前に更新され、使い続けられること（e2e では偽の GitHub を使う）。

#### 2h：外の broker への約束と API

- マシンの中での OAuth のログイン（Claude Code の PKCE と kanata の `Rewrite`）は、別のリポジトリの broker が受け持つ。ログインはマシンごとに持つ。towa は、その broker が頼ってよい約束と、broker が呼ぶ gRPC の API（towa-api の `Check`、`List`、`Watch`）を用意する。割り当てごとに binding を渡し、Credential の付け替えや、マシンの木の共有の一覧の変更（個人から共有へ、一覧の人の入れ替え）でログインが終わるようにする。broker は問い合わせのたびに `Check` で確かめる（[外の broker への約束と API](design/broker-api.md)。2026-12-11 に決めた）。
- 完了条件：broker 役のテスト用のクライアントで、`Check` が割り当て、binding、状態（使える、止まっている、ない）を正しく返すこと。付け替えと共有への変更で binding が変わること。`List` と `Watch` で割り当ての変化を取りこぼさないこと。ほかの source と、登録のない証明書は見えないこと。本物の broker で確かめるまでは、proto を `v1alpha` とする。

#### 2h より後

- GitHub 以外の device flow の相手（2026-12-11 に後に回した）。OAuth App に `scope` と追加のパラメーター（`audience` など）を足し、`verification_uri_complete` を利用者に渡す。client secret を要する相手（Google）は、運用者が秘密を預ける仕組みと合わせて考える。2026-12-22 に、内蔵のログインには足さず、外の broker で扱うことにした（下の「次に進める順」）。
- assertion を受けたサービスが、マシンの egress の Principal を引ける API（使い手のサービスが決まるまで後に回す。スコープの届く範囲と返す内容は、その使い手に合わせて決める。2026-12-11 に決めた）。
- 上位層のアプリとして、SSH の入口を別リポジトリで作る（当面は進めない）。

#### 次に進める順

段階 2 までの機能には、まだ使い手の上位アプリがない。
段階 3 で資源を広げる前に、実際に使って API の過不足を確かめる（2026-12-22 に決定）。

1. **容量と pool**（実装済み）：容量の数え方を改め、thin pool の空きを監視する（[容量の数え方](design/capacity.md)）。
2. **薄い上位アプリ**：別リポジトリで、依頼を一つ最後まで処理するものを作る。マシンは作業場所（リポジトリや用件）ごとに一台とし、複数のセッションで使い回す。同時に使うときの衝突は上位アプリが防ぐ。
3. **ログインの移動**：内蔵の GitHub のログイン（2g）を外の broker に移す（[ADR 6](adr/0006-machine-authority-and-broker.md#改訂の記録)）。それまで、内蔵のログインと外の broker 向けの API には機能を足さない。
4. **段階 3**：上位アプリで要ると分かったものから作る。

このあいだのノードの置き場所は、一台のホストか、すべての部品を載せた一台の EC2 とする。
ノードをまたぐ mTLS、接続の向きの変更、Kubernetes への対応は、towa-api とノードを別のホストに置くときまで進めない。
towa-api は kanata-policy を `towa-1e` ブランチの git のコミットで参照する。CI は `.github/workflows/ci.yml` にあり、KVM の要る試験は含まない。
Project の中のサービス名（[案 A](design/services.md)、[案 B](design/services-kanata.md)）は保留し、試験用の DB は、データを入れた Image から各マシンに持たせる形を先に試す。

### 段階 3：資源を広げる

- フォークと Checkpoint。Checkpoint を元にした Template。
- 動いているマシンのディスクだけのスナップショット（ランタイムクラスをまたいでディスクを引き継ぐため。段階 2 では、親と子が別の Image を使う形を先にした）。
- towa-build（Dockerfile のビルドと `docker export` での取り込み）。
- 後からつなぐ Volume。
- Project ごとの割り当て量（上の「割り当て量」）。

### 段階 4：複数ノード

複数ノードの目標を三段に分け、段階 4 では 1 だけを自前で作る。

1. **台数を伸ばす**：マシンは作ったノードに固定し、ノードが壊れたらそのマシンとディスクは失われる。利用者にはそう明示し、作業の成果を外に出す（git に push するなど）のは上位層の責任とする。
2. **ノードのあいだでマシンを移す**：保守のために、suspended のマシンと Checkpoint を別のノードに運ぶ。
3. **ノードが壊れてもマシンを失わない**：ディスクをノードの外に置くか、複製する。

2 と 3 は、k8s に頼ってよい。
境界は「ノードとディスクは k8s に任せてよいが、マシンの寿命は towa が持つ」とする。

- towa の部品を k8s の上で動かす（towa-api を Deployment と DB の operator で、towa-node を特権つきの DaemonSet で）のはよい。マシンの状態は towa が持ったままである。
- 3 は、k8s のストレージ（CSI のネットワークのブロックデバイス。Rook と Ceph の RBD など）を storage backend の実装の一つとして入れて得る（[ADR 1](adr/0001-disk-model.md)）。ディスクがネットワークにあれば、2 で移すのはメモリのファイルと suspend の状態だけになるので、2 はその上に towa が小さく足す。
- VM そのものを k8s に動かさせる形（KubeVirt、Kata Containers）は取らない。マシンの状態の持ち主が二か所になり（[教訓 2](lessons-from-chloe.md#2-状態の持ち主が三か所に割れている)）、Firecracker のスナップショットの機能も使えないためである。

段階 4 で作るもの：

- 配置（指紋、容量、隔離の強さと同居させる相手の制約）。
- ノードの登録と障害の判定。ノードの側から towa-api につなぐ形にし、NAT の内側にもノードを置けるようにする（2026-12-22 に決定）。端末や exec は、towa-api を再起動しても切れないように、別の中継のプロセスを通す形を設計する。towa-api の中の一か所に閉じ込め、後から k8s の Node の状態を判定の材料に使えるようにする。
- データプレーンの入口の振り分け（ノードの宛先の解決、ノードごとの TLS の証明書、外に公開するポート）。
- Image を OCI のアーティファクトとしてレジストリに書き出し、ノードが取り込むこと。その Image を持つノードを配置の条件にすること。
- ノードをまたいだ restore を、二台のノードで確かめる PoC。

後から k8s に寄せられるように、段階 1 から次を守る。

- towa-node を DaemonSet でも動かせる形にする。ホストの init を前提にせず、設定は towa-api から受け取る。VM を towa-node の子にしない（[ADR 3](adr/0003-state-and-operations.md)）ので、Pod を入れ替えても VM は止まらない見込みである。これはマシンの cgroup を Pod の外に置くなどの条件つきで、まだ確かめていない（[Kubernetes の案](design/kubernetes.md#poc-の合格の条件)）。
- storage backend の interface を、外から渡されたブロックデバイスでも実装できる形にする（[ADR 1](adr/0001-disk-model.md)）。

## 未決事項

- Docker から作った Image の `Cmd` と `Entrypoint` を、起動のときに実行する選択肢を設けるか。
- 使われなくなった Image を消す期限やポリシー。
- PTY セッションが何を持つか。人に向けた生のバイト列の再開だけにするか、AI（towa-mcp）に向けて、端末の画面の状態（vt100 の変換、ANSI の除去）、コマンドの待ちの検出（`tcgetpgrp`）、終了コード（OSC 133）も towa-guest-agent か towa-mcp で持つか。生のバイト列の位置で再開すると、全画面のプログラム（vim、tmux、Claude Code）やリサイズを挟んだときに画面が崩れる。複数のクライアントが同時につないだときの端末の大きさの決め方も決める。
- Git over SSH の代わり。任意の OCI イメージには、chloe の専用の rootfs にあった `/etc/gitconfig`（`git@github.com:` を `https://github.com/` に書き換え、`$GH_TOKEN` を使う helper）がない。towa-guest-agent が `/run` の設定（`GIT_CONFIG_GLOBAL` など）で補うか、上位層か Image の責務にするか。
- suspend のイメージのメモリのファイルを暗号化するか。
- ノードの VMM や runsc を上げるときの、suspended のマシンの扱い。
- 上位層のリポジトリの切り方（SSH の入口、Slack、Web を一つにするか分けるか）。

## 今は扱わないこと

- **Lambda のようなマネージド環境**：現時点では、実行中の状態のスナップショット、PTY セッション、実行環境ごとの送信元アドレスが得られない（VPC の外向き通信は、サブネットとセキュリティグループの組み合わせごとに共有される Hyperplane ENI を通る）。制限が緩んだら改めて検討する。ノードのプロトコルを境界にしているので、そのときは「ノードを持たない実装」をプロトコルの相手として足すことになる。
