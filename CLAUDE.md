# towa で作業するときの決まり

towa は、エージェント基盤のインフラ層である。
Firecracker の microVM と gVisor のサンドボックスを、API で貸し出す。
エージェントの段取りは持たない（責務の線引きは docs/plan.md の「責務の線引き」）。
今どの段階まで進んでいるかは、docs/plan.md の「段階」と README を見る。

## 構成

| crate | 役割 |
| --- | --- |
| `towa-api` | 制御プレーン。axum の HTTP API、sqlx の DB（SQLite と PostgreSQL の両方）、ノードへの望む状態の配布 |
| `towa-node` | ノードのデーモン（root）。Firecracker と gVisor のマシン、dm-thin のディスク、kanata の設定、ローカルの状態（SQLite の store） |
| `towa-guest-agent` | マシンの中の agent。initramfs の `/init` になる（gVisor ではサンドボックスの PID 1）。musl でビルドする |
| `towa-node-proto` / `towa-guest-proto` | gRPC（tonic と prost）の定義と、capability の名前の const |
| `towa-cli` | CLI（`towa`） |
| `towa-broker` | kanata に秘密の値を渡す（任意） |
| `towa-mcp` | API を MCP に変換する別のプロセス（rmcp）。API だけを呼ぶ |

- `.proto` は proto/ にある（towa/node、towa/guest、towa/source、kanata/broker）。
- egress は kanata（別リポジトリ、`../kanata`）が処理し、towa は設定の正を持って配る（ADR 2、docs/design/egress.md）。
- 設計の決定は docs/adr/、機能ごとの設計は docs/design/、振る舞いの仕様は docs/features/*.feature にある。

## 確かめ方

- **lint**：`scripts/lint.sh` が通ること。rustfmt、clippy（`-D warnings`）、ファイルの長さを見る。
  - clippy.toml で、関数は 100 行まで、cognitive complexity は 25 まで。
  - `crates/*/src` のファイルは、`#[cfg(test)]` より前が 800 行まで。超えたらモジュールに分ける。
- **単体と結合の試験**：`cargo test --workspace`。
  - towa-api の試験は、どれも SQLite と PostgreSQL の両方で動く。先に `scripts/pg.sh up` で PostgreSQL を立てる（`TOWA_TEST_PG` で URL を変えられる）。
- **proto の互換**：`scripts/proto-check.sh`。v1 の中では何も壊さない。壊す変更は v2 に入れる。
- **OpenAPI**：HTTP の操作を足したり変えたりしたら、docs/openapi.yaml を手で直し、`scripts/check-openapi.py` で axum の経路と一致することを確かめる。
- **KVM が要る試験**：KVM のホスト sagit で動かす。
  - `scripts/fc-test.sh [filter]`：towa-node の Firecracker と gVisor の試験。
  - `TOWA_E2E=<段階> scripts/e2e-test.sh [postgres]`：端から端までの試験。段階ごとのスクリプトは scripts/e2e/ にある。kanata は `../kanata`（`TOWA_KANATA_DIR`）からビルドされる。

## コードの決まり

- **固定の文字列は enum にする**：誤りの種類、scope、イベントの種類、状態などは、towa-api の `crate::str_enum!`（src/names.rs）で作る。SQL にも `.as_str()` で束縛し、リテラルを書かない。
- **capability は const**：開いた集合（Hello の capability など）は、proto の crate の const にする。新しい機能を agent に足すときは capability を足し、古い版の agent を相手にしたときの振る舞いを決めて試験する（suspend から戻したマシンに古い agent が残るため）。
- **ノードと towa-api は同じ版だけ**：最初のリリースまで、版の違う組み合わせには対応しない（2026-12-22 に決定）。版の照合はまだないので、照合を作るまでは、ノードの新しい機能にも capability を足す。照合ができたら、版のずれのための capability と試験は足さない。ランタイムや設定で変わる能力の capability は残す。
- **DB の移行**：towa-api の `MIGRATIONS`（src/db.rs）に追記する。既存の移行は書き換えない。
- **ノードの store**：`SCHEMA_VERSION`（towa-node/src/store.rs）は、気軽に上げない。store に移行の仕組みはなく、版が違うと開くときに誤りになるので、上げると既存のノードが起動しなくなる。表や列は、古い store でも動く形（`CREATE TABLE IF NOT EXISTS` など）で足す。
- **コードのコメントとコミットのメッセージは英語**、docs/ の文書は日本語で書く。
- コミットのメッセージは、`<領域>: <何をしたか>`（例：`images: ...`、`docs: ...`）。レビューで直したものは `<領域>, after review: ...` とする。

## 作業の進め方

- **段階ごとにレビューする**：段階（または機能）を終えたと報告する前に、サブエージェントにコードをレビューさせ、見つかったものを直す。レビューには差分の範囲とファイルを渡し、自分の結論は渡さない。大きい段階は領域で分ける。報告には、指摘と、それぞれをどうしたかを書く。
- **コミットはこまめに、ローカルだけ**：push しない。PR を作らない。
- **kanata は変えない**：towa の作業で `../kanata` を書き換えない。回避策も作らない。読むのはよい。kanata に要る変更は docs/design/kanata-requests.md に要望として書く。
- **設計の案と決定を分ける**：決まっていない案は docs/design/ に「案」として書く。plan.md、ADR、kanata-requests.md は、利用者が方針を決めてから変える。ADR の決定を覆す案は、どの決定を覆すのかを明記する。
- **報告は日本語**で、japanese-tech-writing の規範に従う。
- **sagit で守ること**：
  - 他のコンテナに触らない。
  - towa を actions-runner に登録するときは、先に聞く。
  - ディスクを空けるために何かを消すときは、先に伝える。
- 秘密の値をコミットしない。
