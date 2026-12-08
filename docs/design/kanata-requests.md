# kanata への要望

towa の設計と段階 0 の PoC、設計レビューで見つかった、kanata に足したい機能をまとめる。
kanata は同じ持ち主のリポジトリなので、towa の段階に合わせて kanata 側で実装する。
それぞれ、足されるまでの towa の回避策も書く。

| 要望 | なぜ要るか | 足されるまでの towa の回避策 | 要る段階 |
| --- | --- | --- | --- |
| カーソルつきで永続化した拒否のイベント | `GET /v1/logs?follow=true` はカーソルを持たず、メモリの中の配信が追いつかなければ黙って記録を捨てる。kanata を再起動すると連番も戻る。拒否は承認の流れの起点なので、取りこぼせない | towa-node が要求のログのファイルを inode とオフセットで追いかける（[ADR 2](../adr/0002-egress-identity.md)） | 1e |
| 自分のアドレスの範囲の宣言（またはアドレスの取り直し） | kanata は自分のアドレスを起動のときに一度だけ取る。起動のあとに作ったホスト側の veth のアドレスを自分のものと知らず、`allow_private` の規則を通してノードの上の待ち受けにつなぎうる | towa-node が nftables の output で、kanata の利用者からマシンのアドレスの範囲への接続を落とす | 1e |
| fake-ip の書き出しと取り込み | fake-ip のアドレスはクライアントごとに独立していて、移す API がない。ノードを移したマシンの中のプロセスは、DNS のキャッシュや keep-alive の接続が持つ fake-ip のアドレスで通信できなくなる | ノードの移動ではプロセスを保たない（外に通信するプロセスを起動し直す） | 4 |
| inject rule と rewrite rule の重なりの警告 | 同じ宛先の同じヘッダーに書く inject rule や、範囲の重なる rewrite rule が一つのクライアントに効くと、ruleset の並び順で結果が変わる。towa はこの状態を作らないと決めた（[egress の設定がマシンにどう効くか](egress-config.md)） | towa が設定を配る前に自分で検査する | 1e |
| 同じ secret を別のヘッダーに書く変更の報告 | `reach_growth` はホストとポートの単位で、同じホストの別のヘッダーに同じ secret を書く変更を報告しない（PoC の[項目 9](poc/09-kanata-secret-change.md)） | towa が Credential と slot の組み合わせで確認する | 1e |
