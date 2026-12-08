# 項目 1：Firecracker の thin のボリュームでの suspend と restore（jailer の中）

- 日付：2026-12-08
- 場所：sagit（Intel Core i9-10900KF、カーネル 6.8.0-149、Ubuntu 24.04）
- 版：Firecracker v1.18.0、jailer v1.18.0、ゲストのカーネル 6.1.155（Firecracker の CI のもの）。ハッシュは sagit の `~/towa-poc/versions.txt`
- スクリプト：`poc/10-fc-boot.sh`、`poc/11-fc-suspend.sh`
- 結果：**合格**（時刻は、ゲストの中で合わせる必要がある）

## 構成

- thin pool は、ルートのファイルシステム（ext4、NVMe）の上の疎なファイルを、ループデバイス（data は direct I/O）で dm-thin にしたもの。ブロックの大きさは 64 KiB。
- rootfs は `docker build` と `docker export` の tar から作った ext4（[ADR 4](../../adr/0004-images.md) の取り込みの流れ）を origin の thin のボリュームに書き、マシンごとに thin のスナップショットを作った。
- PID 1 は towa-guest-agent の代わりの最小の init（`poc/rootfs/towa-init`）。init を持たない Docker のイメージから起動できることも、ここで確かめられた（項目 8 の一部）。
- jailer は cgroup v2 で `memory.max` と `cpu.max` を付け、マシンごとの netns（`tw-<n>`）の中で動かした。ドライブの thin のデバイスは、chroot の中に `mknod` で置いた。
- ゲストのアドレスと MAC はすべての netns で同じ（`172.31.255.2`）にし、netns の中で veth のアドレス（`10.77.<n>.2`）に SNAT した。

## 結果

起動：jailer の起動から SSH がつながるまで 1.5 秒。外への HTTPS が通り、ホストの LAN のアドレスとノード側のアドレスへの接続は遮断された。

suspend と restore（ゲストのメモリ 1 GiB、3 回）：

| 段階 | 時間 |
| --- | --- |
| 一時停止（`PATCH /vm Paused`） | 9 ms |
| スナップショットの書き出し（Full） | 0.65〜0.67 秒 |
| ディスクの thin のスナップショット | 37〜39 ms |
| 新しい jail の起動と `snapshot/load`（`resume_vm: false`） | 0.31 秒 |
| ドライブの指し直しと再開 | 22 ms |
| 再開から SSH がつながるまで | 0.2 秒 |

ゲストのメモリが 4 GiB のときは、スナップショットの書き出しに 15 秒かかった。
メモリのファイルは、ゲストが使っていないページを含めてメモリと同じ大きさ（4 GiB）で書かれ、疎にならなかった。
1 GiB の 4 倍よりはるかに長いのは、ホストのページキャッシュの書き戻しの上限（`vm.dirty_ratio` が 20%）に当たったためと推測しているが、確かめていない。

保たれたもの：

- tmux のセッション、開発用サーバー（`python3 -m http.server`）、ファイルに書き続けるループが、同じ PID で動き続けた。開発用サーバーは restore のあとも応答した。
- 外への HTTPS が、同じ netns（同じ egress の身元）のまま通った。
- 強制的に止めたあとの `e2fsck -n` で、ファイルシステムに誤りはなかった。

時刻：

- restore の直後のゲストの時刻は、suspend していた時間だけ遅れていた（10 秒の suspend で 11〜12 秒）。
- `snapshot/load` に `clock_realtime: true` を付けても、遅れは変わらなかった（ホストのクロックソースは `tsc`）。ゲストのクロックソースは確かめていない。
- ゲストの中で `date -s` で合わせれば合う。計画どおり、towa-guest-agent が restore の直後に時刻を合わせる。

## ADR への影響

- ADR 1：「`snapshot/load` を再開せずに読み込み、jailer の chroot の中でドライブを指し直してから再開する」手順が成り立つ。suspend の時点でディスクの thin のスナップショットを取る費用も小さい（40 ms 程度）。
- 計画の「容量」：メモリのファイルはゲストのメモリと同じ大きさになり、書き出しの時間がメモリの大きさに対して線形より悪くなりうる。差分のスナップショット（項目 2）と、書き出しの速さの制御（同時に suspend する数の制限）が要る。
- 時刻合わせは towa-guest-agent の必須の機能になる。`clock_realtime` に頼る前に、ゲストのクロックソースを確かめる。
- このホストでは Docker が iptables の FORWARD の既定の方針を DROP にしていて、マシンの通信が通らなかった。towa-node は、Docker が同居するノードでは `DOCKER-USER` に規則を足す必要がある。
