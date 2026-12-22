# 設計のレビューと判断（2026-12-22）

b665e6e の設計とコードを、chloe、sandstorm、sandswap、過去の会話と比べてレビューした。
コードは読んだだけで、試験と実機での確認はしていない。
[2026-12-17 の台帳](2026-12-17-ledger.md)と重なるものは、前提が変わったものだけを挙げる。

## 決めたこと

利用者が 2026-12-22 に決めた。

| 論点 | 決定 | 反映先 |
| --- | --- | --- |
| 半年ほどのノードの置き場所 | 一台のホストと AWS の EC2。EC2 では一台にすべてを置く | 計画の「次に進める順」 |
| suspended のマシンの復元 | 保証しない。空きがなければ待たせて知らせる | 計画の「容量」、[容量の案](../design/capacity.md) |
| vCPU の割り当ての超過 | 倍率をノードの設定で決める。メモリの超過は認めない | 同上 |
| 次に作るもの | 段階 3 より先に、薄い上位アプリを作る | 計画の「次に進める順」 |
| ノードの故障 | マシンのディスクを失ってよい | 計画の段階 4（元の決定のまま） |
| サービス名（案 A、案 B） | 保留する。先にデータ入りの Image を試す | [案 A](../design/services.md)、[案 B](../design/services-kanata.md) |
| GitHub のログイン | 上位アプリの後に、外の broker に移す。それまで内蔵のログインに機能を足さない | [ADR 6](../adr/0006-machine-authority-and-broker.md)、[ログインの設計](../design/logins.md) |
| ノードと towa-api の版 | 最初のリリースまで、同じ版だけを認める。マシンの中の agent の版のずれには、今までどおり対応する | 計画の「構成」、[プロトコル](../design/protocols.md)、CLAUDE.md |
| 上位アプリのマシンの単位 | 作業場所（リポジトリや用件）ごとに一台とし、複数のセッションで使い回す | 計画の「次に進める順」 |

## 指摘

| ID | 指摘 | 扱い |
| --- | --- | --- |
| R1 | towa-api が stopped と suspended のマシンの vCPU とメモリも数えるので、suspend しても新しいマシンを作れない（`crates/towa-api/src/api/machines/create.rs`） | 直す（[容量の案](../design/capacity.md)） |
| R2 | thin pool の空きとメタデータを監視していない。ADR 1 の決定に反する（`crates/towa-node/src/runtime/thin.rs` の `check_health`） | 直す（同上） |
| R3 | towa-api が、push していない kanata のブランチ `towa-1e` の crate をパスで参照する。ほかの環境ではビルドできない | 利用者が kanata の側で公開するのを待つ |
| R4 | 段階 1a の完了条件にある CI がない | R3 のあとに作る |
| R5 | ノードの間で共通の assertion の鍵、ノードを確かめない broker（台帳の S18）、接続の向き（S52）は、ノードが複数になると問題になる | 一台の構成では先送りを続ける。複数にする前に決める（[Kubernetes の案](../design/kubernetes.md#共通の前提)） |
| R6 | 計画の「Pod を入れ替えても VM は止まらない」は確かめていない | PoC を条件にする（[Kubernetes の案](../design/kubernetes.md#poc-の合格の条件)） |
| R7 | 計画は towa-node の側から登録すると書くが、実装は towa-api からつなぐ | 計画を実装に合わせた |
| R8 | Project ごとの割り当て量がないまま、マシンが子を作れる（S49） | 段階 3 のまま。子の数は `spawn` の方針で抑える |

## 決めていないこと

- [容量の案](../design/capacity.md#決めること)の細部。
- 版の照合に使う値。今の `node_version` は crate の版（`0.0.0`）で、ビルドの違いを区別できない。
- 同じ版だけを認めるあいだ、ノードのプロトコルの `v1` で互換を壊してよいか。今は `scripts/proto-check.sh` の決まりを変えない。
- 外の broker に移すときの、すでにあるログインの引き継ぎ。
- SQLite と PostgreSQL の両対応を続けるか。
