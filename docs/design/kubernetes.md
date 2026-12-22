# Kubernetes に載せる方法（案）

この文書は案であり、まだ決めていない。
2026-12-22 に、当面のノードの置き場所を「一台のホスト」と「すべてを載せた一台の EC2」に決めたので、Kubernetes への対応は急がない。
[計画の段階 4](../plan.md#段階-4複数ノード)の境界（ノードとディスクは任せてよいが、マシンの寿命は towa が持つ）は変えない。

## 段の分け方

| 段 | 内容 | 始める条件 |
| --- | --- | --- |
| K0 | towa-api、towa-broker、towa-mcp、DB だけを載せ、ノードは外に置く | ノードを towa-api と別のホストに置くとき |
| K1 | towa-node を専用のノードの DaemonSet にする | 下の PoC に合格したとき |
| K2 | ディスクを CSI のネットワークのブロックデバイスに置く | ノードの故障でディスクを失えなくなったとき |
| K3 | CRD を入口として足す。正は towa の DB のまま | Kubernetes から宣言したい使い手が出たとき |

マシンを Pod にする形（KubeVirt、Kata Containers、agent-sandbox）は取らない。
マシンの状態の持ち主が二か所になるためである。
agent-sandbox は、suspend で Pod を消し、メモリの状態は GKE の Pod snapshots のような別の仕組みがなければ残らない（<https://github.com/kubernetes-sigs/agent-sandbox> の Go のクライアントの README）。

## 共通の前提

- **TLS**：今の towa-api と towa-node は、ループバック以外で待ち受けない。
- **ノードの認証**：towa-broker は、問い合わせたノードを確かめない。ノードが複数になると、侵害された一台が、別のノードのマシンに結びついた Credential の値を引ける。証明書のノードと、マシンを置いたノードを照らし合わせる。
- **接続の向き**：今は towa-api からノードにつなぐ。別のホストに置く段階で、ノードから towa-api につなぐ形に替える（2026-12-22 に決定）。端末や exec の中継の形は決めていない。
- **towa-api は一つだけ**：制御ループに担当の取り合いがないので、Deployment は `replicas: 1` と `Recreate` にする（[towa-api の設計](api.md)）。
- **kanata の鍵**：assertion の署名鍵は全ノードで共通である（[ADR 2](../adr/0002-egress-identity.md)）。ノードごとに分けるなら、ADR 2 の決定を改める。

## towa-node の依存と Pod の設定（K1）

| 依存 | Pod での扱い |
| --- | --- |
| マシンのプロセス | `hostPID` を使う。cgroup は Pod の外（ホストの側）に置く |
| 隔離の検査がホストの netns として `/proc/1/ns/net` を見る | `hostPID` と `hostNetwork` を使う |
| netns と、gVisor のディスクのマウント | hostPath を `Bidirectional` で伝播させる |
| jail のハードリンク | jail と元のファイルを、同じファイルシステムの hostPath に置く |
| dm-thin、loop、KVM | 特権コンテナにする。pool はノードの初期化で作る |
| nftables と kanata | `hostNetwork` を使う。kanata は、別に更新できるように別の DaemonSet にする |
| 復元の指紋 | インスタンスタイプと OS のイメージを固定する |

一体型の Docker イメージは使わない。
ホストの PID の名前空間での起動を断り、止まるときに全マシンを終わらせるためである。

### 資源の会計

マシンの cgroup を Pod の中に置くと、Pod を消したときにマシンも終わると見ている（コンテナのランタイムが cgroup の中のプロセスを終わらせるため。まだ試していない）。
外に置くと、スケジューラからメモリの使用が見えない。

マシンを残すために外に置き、ノードを towa の専用にする。
さらに、マシンに使わせる分を kubelet の `systemReserved` か Pod の `requests` で押さえ、ほかの Pod が入らないようにする。

### 更新と縮小

- DaemonSet の `updateStrategy` は `OnDelete` にし、入れ替える時期を運用者が決める。
- ノードを消すと、その上のマシンは失われる。自動の縮小の対象から外し、消す前に towa の側で新しい配置を止めて、利用者に知らせる。

## PoC の合格の条件

計画の「Pod を入れ替えても VM は止まらない」は、まだ確かめていない。
次の三つを確かめてから K1 に進む。

1. Pod を消してもマシンと実行中の exec が続き、新しい Pod がマシンを引き取ること。kubelet とコンテナのランタイムの再起動でも同じであること。
2. CNI があるノードで、マシンの通信が kanata の外に漏れないこと。`10.77.0.0/16` と `198.18.0.0/15` が、Pod と Service のアドレスの範囲と重ならないこと。
3. メモリが足りなくなったとき、kubelet がほかの Pod を巻き込んで退避させないこと。

## 確かめていないこと

- EKS のマネージドのノードグループで、ネストした仮想化を有効にできるか。利用者の報告はあるが、公式の文書では確かめていない（<https://github.com/aws/containers-roadmap/issues/2784>）。
- ネストした仮想化での Firecracker の性能。AWS は、性能や遅延に厳しい用途ではベアメタルの検討を勧めている（<https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/amazon-ec2-nested-virtualization.html>）。
- Google の Agent Substrate との比較。多数の眠った環境を少数の Pod に載せる点が towa の境界と近いが、調べたのは発表と二次情報だけである。
