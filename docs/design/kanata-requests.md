# kanata への要望

towa の設計と段階 0 の PoC、設計レビューで見つかった、kanata に足す機能をまとめる。
kanata は同じ持ち主のリポジトリなので、どれも kanata 側で実装される前提とし、towa は回避策を作らない。
towa の段階が下の「要る段階」に達するまでに、kanata 側で実装する。

| 要望 | なぜ要るか | towa での使い方 | 要る段階 |
| --- | --- | --- | --- |
| カーソルつきで永続化した拒否のイベント | 今の `GET /v1/logs?follow=true` はカーソルを持たず、メモリの中の配信が追いつかなければ黙って記録を捨てる。kanata を再起動すると連番も戻る。拒否は承認の流れの起点なので、取りこぼせない | towa-node がカーソルで読み、towa-api のイベントにする（[ADR 2](../adr/0002-egress-identity.md)） | 1e |
| 自分のアドレスの範囲の宣言 | kanata は自分のアドレスを起動のときに一度だけ取る。起動のあとに作ったホスト側の veth のアドレスを自分のものと知らず、`allow_private` の規則を通してノードの上の待ち受けにつなぎうる | towa-node が、マシンのアドレスの範囲（`10.77.0.0/16`）を設定で宣言する | 1e |
| fake-ip の書き出しと取り込み | fake-ip のアドレスはクライアントごとに独立していて、移す API がない | フォークでは、親のクライアントの fake-ip を子に移す。ノードの移動では、移す先の kanata に移す | フォークは 3、移動は 4 |
| inject rule と rewrite rule の重なりの警告 | 同じ宛先の同じヘッダーに書く inject rule や、範囲の重なる rewrite rule が一つのクライアントに効くと、ruleset の並び順で結果が変わる。towa はこの状態を作らないと決めた（[egress の設定がマシンにどう効くか](egress-config.md)） | towa はこの警告を誤りとして扱い、変更を拒否する | 1e |
| 同じ secret を別のヘッダーに書く変更の報告 | `reach_growth` はホストとポートの単位で、同じホストの別のヘッダーに同じ secret を書く変更を報告しない（PoC の[項目 9](poc/09-kanata-secret-change.md)） | `reach_growth` と同じく、確認を求める | 1e |

## 実装の状況

2026-12-09 に、kanata の `ed2b531`（origin の最新）で確かめた。
1e で要る四つは、まだどれも入っていない。

| 要望 | 確かめたこと |
| --- | --- |
| カーソルつきで永続化した拒否のイベント | 拒否を読めるのは `GET /v1/logs?follow=true` だけで、カーソルはない（OTLP の送り出しにもない） |
| 自分のアドレスの範囲の宣言 | 設定にない。`docs/deployment.md` に、起動のあとに増えたアドレスの制限が残っている |
| inject rule と rewrite rule の重なりの警告 | rewrite には `rewrite-shadowed` がある。同じヘッダーに書く inject rule の重なりの警告はない |
| 同じ secret を別のヘッダーに書く変更の報告 | `reach_growth` の宛先（`Destination`）にヘッダーの欄がない |

同じ日に、towa は回避策を作らず、kanata 側で実装されるのを待ってから 1e に入ると決めた。

2026-12-10 に、1e で要る四つを kanata のブランチ `towa-1e` で実装した（形は [egress（段階 1e）](egress.md#kanata-側の変更)）。
フォークとノードの移動で要る fake-ip の書き出しと取り込みは、段階 3 で実装する。
