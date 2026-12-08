# 項目 6：kanata の横取り、身元、プレースホルダーの引き継ぎ

- 日付：2026-12-08
- 場所：[項目 1](01-fc-thin-suspend.md) と同じ
- 版：kanata `ed2b531`（2026-12-07）。Firecracker と runsc は項目 1、3 と同じ
- スクリプト：`poc/16-kanata.sh`、設定は `poc/kanata/`
- 結果：**合格**

## 構成

- kanata はノードに一つ、managed mode で、一般の利用者の権限で動かした。横取りは redirect、DNS は fake-ip。
- 横取りの規則は `kanata nft-rules --interface 'tw*'` の出力をそのまま入れた。マシンの通信は、netns の中で `10.77.<n>.2` に SNAT されてから、ホスト側の veth（`tw<n>h`）に届く。kanata はこのアドレスでクライアントを識別する。
- PoC の nftables のテーブル（`inet towa-poc`）は、`tw` で始まるインターフェースからホストへの通信を落としている。kanata の待ち受けのポートへの通信だけは、そこで通すようにした。nftables では、どのテーブルの drop も最終的な判定になるためである。
- 設定は、env の secret source、許可の規則とプレースホルダーの差し替えを持つ ruleset、profile を最初に入れ、クライアントはマシンを作ったあとに API で登録した。

## 結果

kanata の起動より後に、Firecracker の VM と gVisor のサンドボックスを作った。

| 確かめたこと | Firecracker | gVisor |
| --- | --- | --- |
| 未登録のマシンの通信が遮断される | 遮断 | 遮断 |
| 登録したあと、`proxy.internal` の `whoami` で自分のクライアントが返る | ○ | ○ |
| ゲストが `GET http://proxy.internal/v1/placeholders` でプレースホルダーを読める | ○ | ○ |
| 許した宛先（example.com）に届く | 200 | 200 |
| 許していない宛先が、profile の `hint` つきで拒否される | 403 | 403 |
| プレースホルダーが、宛先で本物の値に置き換わる | ○ | ○ |
| プレースホルダーを別の宛先に送ると拒否される（`placeholder-to-unbound-host`） | 403 | 403 |
| suspend（gVisor は checkpoint）と restore のあとも、同じクライアントとして同じプレースホルダーで通る | ○ | ○ |
| クライアントを消して作り直し、`POST /v1/placeholders` で前の値を登録すると、ゲストのプロセスが前の値のまま通る | ○ | 試していない |

拒否は `GET /v1/logs?decision=blocked` で、クライアントの名前、宛先、理由とともに読めた。
クライアントの登録の応答には `reach_growth`（シークレットが届く宛先が増えたこと）が入っていて、ADR 2 の確認に使える。

## 手順の途中で見つかったこと

- 最初は、`--interface` に `tw*h` を渡した。nftables のワイルドカードは末尾の `*` だけなので、どのインターフェースにも当たらず、未登録のマシンの通信が kanata を通らずに外へ出た。kanata は、横取りされていないことに気付けない（kanata の文書のとおり）。towa-node は、マシンを起動するたびに、ゲストから `proxy.internal` の `whoami` を確かめる必要がある。
- runsc はネットワークのアドレスを自分のネットワークスタックに移すので、gVisor のマシンでも、kanata から見える送信元は netns の SNAT のアドレスのまま変わらなかった。

## ADR への影響

- ADR 2 の「身元はマシンに固定する」「同じノードでの restore では入れ直しが要らない」「移動では `POST /v1/placeholders` で同じ値を登録する」は、どれも今の kanata で成り立つ。
- ADR 2 の段階 0 の確認のうち、「起動したあとに増えた tap や veth が横取りされること」は、ワイルドカードを正しく書けば成り立つ。
- towa-node の完了条件の「ネットワークの遮断を起動のたびに検証する」に、「kanata の `whoami` が自分のクライアントを返すこと」を加える。
