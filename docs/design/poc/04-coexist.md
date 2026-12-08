# 項目 4：Firecracker と gVisor を同じノードで動かす

- 日付：2026-12-08
- 場所と版：[項目 1](01-fc-thin-suspend.md)、[項目 3](03-gvisor-checkpoint.md) と同じ
- スクリプト：`poc/14-coexist.sh`
- 結果：**合格**

Firecracker の VM と gVisor のサンドボックスを同時に動かし、それぞれから TCP の接続を試みた。

| 宛先 | Firecracker から | gVisor から |
| --- | --- | --- |
| もう一方のマシン（netns 側のアドレス、ホスト側のアドレス） | 遮断 | 遮断 |
| 自分の netns のホスト側のアドレス（sshd） | 遮断 | 遮断 |
| ホストの LAN のアドレス（sshd） | 遮断 | 遮断 |
| ホストの Tailscale のアドレス | 遮断 | 遮断 |
| Docker のブリッジ（172.17.0.1） | 遮断 | 遮断 |
| 同じホストの chloe のマシンの範囲（10.250.0.0/16） | 遮断 | 遮断 |
| インターネット（HTTPS） | 通る | 通る |

遮断は、ホストの nftables の専用のテーブル（`inet towa-poc`）の規則で行っている。

- ホストに宛てた通信：`tw` で始まるインターフェースから来たものを、確立済みの応答を除いて落とす。
- 転送する通信：マシンどうしの通信と、私用のアドレスの範囲への通信を落とす。

Docker が iptables の FORWARD の既定の方針を DROP にしているので、`DOCKER-USER` に `tw` で始まるインターフェースだけを通す規則を足した（[項目 1](01-fc-thin-suspend.md)）。

この結果は、項目 6 で kanata を入れる前のものである。
kanata を入れると、外への通信はすべて kanata を通るように変わる。
