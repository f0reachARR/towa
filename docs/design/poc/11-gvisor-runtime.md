# 項目 11：gVisor のランタイムの前提（段階 1b の spike）

- 日付：2026-12-09
- 場所：[項目 1](01-fc-thin-suspend.md) と同じ（sagit）
- 版：runsc release-20261207.0（プラットフォームは systrap）
- 結果：**合格**（runsc のフラグを 2 つ足す必要があった）

towa-node の gVisor のランタイムを書く前に、手のスクリプトで次の 4 点を確かめた。
rootfs は ext4 のファイルをループデバイスでホストに `nosuid,nodev` でマウントしたもので、runsc は `--overlay2=none --network=none` で動かした。

## ホストから towa-guest-agent のソケットにつなげるか

つなげた。
`--host-uds=create` を付けると、サンドボックスの中で作った Unix ソケットが、bind mount の元のホストのディレクトリに現れる。
ホストから HTTP/2 で gRPC を呼ぶと、towa-guest-agent が答えた。
`open` と `all` は、サンドボックスからホストのソケットにつなぐことを許すので使わない。

## サンドボックスが終わったあとの姿

| 終わり方 | `runsc state` | 残るプロセス | `delete --force` | ホストの umount |
| --- | --- | --- | --- | --- |
| PID 1 が終わる | `stopped`（すぐ答える） | なし | すぐ終わる | すぐできる |
| Sentry に SIGKILL | `stopped`（すぐ答える） | なし | すぐ終わる | すぐできる |
| Sentry に SIGSTOP | 答えない（20 秒で打ち切った） | Sentry、gofer | 答えない | できない |

SIGSTOP で止まったサンドボックスには、cgroup の `cgroup.kill` が効いた。
そのあとは `runsc state` が `stopped` と答え、`delete --force` も umount もすぐ済んだ。
そこで towa-node は、マシンが動いているかを runsc に聞かず、cgroup の `cgroup.procs` が空かどうかで決める。
止めるときの最後の手段も `cgroup.kill` にする。
`runsc delete --force` は、知らないコンテナにも 0 を返すので、何度呼んでもよい。

## cgroup v2

OCI の spec の `cgroupsPath` と `resources` で、`memory.max` が付いた。
Sentry と gofer の両方が、その cgroup に入った。
cgroup は `runsc delete` が消す。

## ゲストから見える違い

- **setuid**：既定では効かない。runsc に `--allow-suid` を付け、OCI の spec の `noNewPrivileges` を `false` にすると効いた。ホストのマウントが `nosuid` でも効く（setuid の判断は Sentry がする）。
- **ファイルの capability**：効いた。ただし `CAP_NET_RAW` は `--net-raw` なしでは gVisor にないので、それを持つファイルの実行は `EPERM` になる。
- **`reboot()`**：`ENOSYS`。towa-guest-agent は、サンドボックスでは PID 1 が終わることで電源を切る。
- **`boot_id`**：サンドボックスごとに変わる。
- **`dmesg`**：gVisor の作りものなので、ゲストのカーネルの記録は読めない。

## `overlay2=none` と `root:self` の速さ

[ADR 1](../../adr/0001-disk-model.md) で `none` に決めたときに、段階 1b で測るとしたもの。
同じ ext4 のファイルの上で、それぞれ 3 回ずつ測り、最も速い値を取った。

| 測ったもの | `none` | `root:self` | ホスト（同じ ext4） |
| --- | --- | --- | --- |
| 空のファイルを 20000 個作って sync | 0.84 秒 | 0.21 秒 | 0.30 秒 |
| `/usr`（1971 ファイル）の `cp -a` と sync | 0.75 秒 | 0.46 秒 | |
| その写しの `rm -rf` と sync | 0.74 秒 | 0.47 秒 | |
| 4 KiB を `O_DSYNC` で 2000 回 | 2.11 秒 | 0.02 秒 | 2.05 秒 |
| 1 GiB を書いて fsync | 1.19 秒 | 0.32 秒 | |

`root:self` の fsync が速いのは、書いたものがメモリの上の層に入り、ディスクに届いていないためである。
`none` の fsync は、ホストとほぼ同じ速さでディスクに届いた。
メタデータの多い操作では、`none` はホストの約 2.8 倍、`root:self` の約 4 倍の時間がかかった。
gofer を通るためである。

## ADR への影響

- ADR 1 の `overlay2=none` は変えない。`root:self` の速さは、fsync が永続にならないことと引き換えであり、ディスクのスナップショットの意味も Firecracker とずれる。メタデータの多い操作が遅くなることは記録しておく。
- ADR 4 の gVisor の通信路（`/run/towa/` に bind mount した Unix ソケット）は、`--host-uds=create` で成り立つ。
