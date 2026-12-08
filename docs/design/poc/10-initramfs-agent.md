# 項目 10：initramfs の towa-guest-agent と vsock（段階 1a の spike）

- 日付：2026-12-09
- 場所：sagit。Firecracker と jailer は v1.18.0
- ゲストのカーネル：Linux 6.18.57（Firecracker v1.18.0 の `microvm-kernel-ci-x86_64-6.18.config` に `images/guest/kernel/towa.config` を重ねたもの。`images/guest/kernel/build.sh`）
- スクリプト：`poc/spike-agent`（使い捨てのエージェント）、`poc/20-agent-spike.sh`
- 結果：**合格**（VMGenID の確認だけ残る）

## 確かめたこと

[ADR 4](../../adr/0004-images.md) の改訂で決めた「towa-guest-agent を initramfs で渡し、Image に root を移しても PID 1 のまま動き続ける」と、[プロトコルの設計](../protocols.md)の「ホストがゲストの待ち受けにつなぎ、restore のあとはつなぎ直す」が成り立つか。

Image は、何も足していない `ubuntu:24.04` を `docker export` して ext4 にしたもので、`ip`、sshd、systemctl、getcap のどれも入っていない。
マシンにはネットワークのデバイスを一切つながず（段階 1a では外への通信を持たせない）、ドライブは `discard: true` と Sync の I/O エンジン、`/entropy` を有効にした。

## 結果

| 確かめたこと | 結果 |
| --- | --- |
| 起動の開始から、エージェントが vsock で応答するまで | 0.30 秒 |
| エージェントの PID と実行ファイル | PID 1、`/init`（initramfs の中のもの） |
| root | `/dev/vda` の ext4（Image） |
| Image の中のコマンドの exec（`cat /etc/os-release`） | 動いた（Ubuntu 24.04.5） |
| virtio-rng | `virtio_rng.0` が使われていた |
| VMGenID | 確かめられなかった（下記） |
| 新しい jail での restore（ドライブを指し直して再開）から、エージェントが応答するまで | 0.05 秒 |
| restore のあとの boot id | 同じ |
| restore の前に起動した背景のプロセス | 動き続けていた |
| restore のあとの exec | つなぎ直して動いた |

- エージェントは initramfs の中で `/dev/vda` をマウントし、`MS_MOVE` で新しい root を `/` に移して `chroot` した。Image の中のものは何も exec していないので、init もシェルもない Image でも PID 1 として動き続けた。
- restore の前の vsock の接続は閉じられ、ゲストの待ち受けは残った。ホストからつなぎ直すと、そのまま応答した（Firecracker の文書の「Vsock device reset」のとおり）。
- ネットワークのデバイスには、`lo` のほかにカーネルの設定から `dummy0` が現れた。外への経路はない。

## 残ったこと

- **VMGenID**：`/sys/bus/acpi/drivers/vmgenid` にデバイスが結びついていなかった。Linux 6.10 以降の vmgenid のドライバーは ACPI のドライバーから platform のドライバーに変わったので、見る場所が違う可能性がある。restore のあとのカーネルの乱数が作り直されるかは、towa-guest-agent を作る段階 1a の中で、ドライバーの場所と `getrandom()` の値の違いで確かめる。
- 拡張属性（ファイルの capability）が Image の取り込みで保たれるかは、Image の取り込みを作るときに、起動したゲストの中の `getcap` で確かめる（この Image には `getcap` がない）。
