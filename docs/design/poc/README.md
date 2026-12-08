# 段階 0：前提の確認（PoC）の手順書

[計画](../../plan.md#段階-0前提の確認poc) の段階 0 で確かめる 9 項目の手順と、合格の基準を定める。
結果はこのディレクトリに項目ごとのファイル（`01-fc-thin-suspend.md` など）として記録し、ADR 1、2、4、5 を確定する。

## 進め方

段階 0 は、設計の前提が成り立つかを確かめる段階であり、towa-node の実装を始める段階ではない。
そのため、手順は使い捨てのシェルスクリプト（Firecracker の API は `curl --unix-socket`、gVisor は `runsc`）で行い、リポジトリの `poc/` に置く。
Rust の実装は、段階 1a で sandstorm のノードの部分を取り込むところから始める。
スクリプトで済ませるのは、前提が崩れたときに捨てるものを少なくするためである。

各項目の記録には、次を書く。

- 使った版（ホストのカーネル、Firecracker、runsc、kanata のコミット、ゲストのカーネル）
- 実行した手順（スクリプトのコミット）
- 測った値
- 合格か不合格か、と ADR への影響

## 環境

### 必要なもの

- `/dev/kvm` と、root の権限（dm-thin、netns、nftables、jailer に要る）。
- thin pool に使えるディスク：少なくとも 100 GB。項目 7 の同時の restore では、メモリのファイルが「マシンのメモリ × 台数」だけ要る。
- メモリ：32 GB 以上の空き（項目 7 で 1 GB のマシンを数十台）。
- ノードのネットワークの設定を壊してもよいこと。kanata の横取りと netns の規則は、ホストの nftables を書き換える。

### 使うホスト

PoC は sagit で行う（2026-12-08 に決定）。

- Intel Core i9-10900KF（20 スレッド）、メモリ 62 GB（空きは 23 GB 前後）、Ubuntu 24.04、カーネル 6.8.0-149。
- ルートのファイルシステム（ext4、NVMe）に 200 GB の空きがある。thin pool は、その上の疎なファイルをループデバイスにして作る。
- パスワードなしで sudo が使え、入れ子の仮想化も有効である。
- ほかに chloe-node（`cw*`、`10.250.0.0/16`）、Docker（`172.16.0.0/12`）、Pterodactyl が動いている。PoC は、インターフェースの名前を `tw` で始め、アドレスを `10.77.0.0/16` にし、nftables は専用のテーブル（`inet towa-poc`）だけを使う。
- メモリの空きが 23 GB 前後なので、項目 7 の台数とマシンの大きさは、それに合わせて減らす。

最初の候補だった手元のホストは、ルートのディスクの空きが足りず、sudo にパスワードが要るので使わない。

### 共通の準備

1. 版を固定して取得する：Firecracker と jailer（最新のリリース）、runsc（最新のリリース）、Firecracker の CI が公開しているゲストのカーネル。取得した版とハッシュを `poc/versions.txt` に書く。
2. kanata を `~/ghq/github.com/f0reachARR/kanata` のコミットを固定してビルドする。
3. ゲストの rootfs を OCI イメージ（Ubuntu 24.04 に `tmux`、`python3`、`curl` を足したもの）から ext4 で作る。PID 1 には、最小の init のスクリプト（ネットワークの設定、時刻合わせ、シリアルのシェル）を置く。towa-guest-agent の代わりである。
4. thin pool を作る（`dmsetup` で直接作る方法と LVM thin pool の両方で作り、扱いやすさを比べる。計画の未決事項）。rootfs を thin のボリュームに書き、それを origin にする。
5. ネットワーク：マシンごとに netns を作り、その中に tap（Firecracker）か veth（gVisor）を置く。ゲストのアドレスと MAC は固定し、netns の外のアドレスとは NAT で対応づける（計画の「スナップショットの設計」）。

## 項目

### 1. Firecracker：thin のボリュームでの suspend と restore（jailer の中）

確かめること：jailer の chroot と cgroup の上限の中で、thin のボリュームを使ったマシンを suspend し、別の Firecracker のプロセスで戻せること。

手順：

1. origin の thin のスナップショットからマシンのボリュームを作り、jailer で起動する（cgroup v2 でメモリと CPU に上限）。
2. ゲストで `tmux` のセッションを作り、中で `python3 -m http.server` を動かし、ファイルに書き込み続けるループを動かす。外への通信（`curl https://example.com`）が通ることも確かめる。
3. `PATCH /vm {"state":"Paused"}` で止め、`PUT /snapshot/create`（Full）でメモリと状態を書く。同時に、マシンのボリュームの thin のスナップショットを取る。書き出しは一時的な名前で行い、終わってから名前を変える。
4. Firecracker を終了し、新しい jailer の chroot を作る。そこへスナップショットとボリュームを置く。
5. `PUT /snapshot/load` を `resume_vm: false` で送り、`PATCH /drives/rootfs` でドライブを新しいパスに指し直してから、`PATCH /vm {"state":"Resumed"}` で再開する。`clock_realtime` を使う場合と、ゲストの中で時刻を合わせる場合の両方を試す。

合格の基準：

- tmux のセッションと HTTP サーバーが、同じ PID で動き続けている。
- 書き込みのループが続き、`fsck` で（停止後に）ファイルシステムが壊れていない。
- 時刻が実時間に合う。外への通信が通る。
- suspend と restore のそれぞれにかかった時間（メモリ 1 GB と 4 GB）を記録する。

不合格のとき：ドライブを指し直せなければ、復元先のパスを suspend のときと同じにする方式に変える（ADR 1）。

### 2. Firecracker：差分のスナップショット

確かめること：差分のスナップショット（`snapshot_type: Diff`）が、読み込んだあとに書いたページだけを含むこと。

手順：

1. 項目 1 のマシンを `track_dirty_pages: true` で戻す。
2. ゲストで既知の量（例えば 100 MB）のメモリを書く。
3. Diff のスナップショットを取り、メモリのファイルの実際の使用量（`du`、疎なファイルとして）を測る。
4. 元の Full のメモリのファイルに差分を重ねて（Firecracker の `snapshot-editor` など）、そこから戻す。

合格の基準：差分の大きさが書いた量に近く、重ねたものから項目 1 と同じ基準で戻せる。

不合格のとき：suspend のたびに Full を書く。メモリのファイルの容量の見積もり（計画の「容量」）を見直す。

### 3. gVisor：thin のボリュームの上での checkpoint と restore

確かめること：rootfs と overlay の上の層を thin のボリュームに置いたまま、`runsc checkpoint` と `runsc restore` でファイルの内容とプロセスが保たれること。

手順：

1. thin のボリュームをホストでマウントし、rootfs のディレクトリとして OCI の bundle を作る。overlay の上の層（ファイルで裏打ちされた tmpfs）の置き場所も、このボリュームの上にする。
2. `runsc run` で起動し、項目 1 と同じプロセスを動かす。
3. `runsc checkpoint --image-path=<dir>` で checkpoint を取り、ボリュームの thin のスナップショットを取る。
4. 新しいコンテナを `runsc create` で作り、`runsc restore --image-path=<dir>` で戻す。

合格の基準：

- プロセスと書いたファイルの内容が保たれる。
- 書いたファイルの内容が、checkpoint のメモリのファイルの中にあるのか、ボリュームの上の層にあるのかを確かめて記録する。メモリのファイルの側にしかないなら、ディスクのスナップショットは要らないが、checkpoint の大きさが書いた量だけ増える。

不合格のとき：gVisor の suspend のディスクの扱いを ADR 1 で別に定める。

### 4. Firecracker と gVisor を同じノードで動かす

確かめること：二つのランタイムのマシンが、同じノードで同時に動き、互いと node から隔離されること。

手順：項目 1 と 3 のマシンを同時に動かし、それぞれから、もう一方のマシン、ホストの待ち受け（sshd など）、ノードの管理用のアドレスに接続を試みる。

合格の基準：接続はすべて拒否され、外への通信だけが通る（項目 6 の前は、NAT で直接）。

### 5. フォークと Volume

確かめること：同時にいくつかフォークでき、Volume をつないだマシンも suspend とフォークができること。

手順：

1. マシンに 2 本目のドライブ（Volume）をつないで起動し、両方のドライブに書き込む。
2. suspend し、そのスナップショットから子を 10 台同時に戻す。子には、すべてのディスクの thin のスナップショットを渡す。
3. 子のそれぞれで別の内容を書き、親と子のあいだで内容が混ざらないことを確かめる。

合格の基準：子がすべて戻り、ディスクの内容が独立している。子の起動の時間と、メモリのファイルを共有したときのホストのメモリの使用量を記録する。

### 6. kanata：横取り、身元、プレースホルダーの引き継ぎ

確かめること：

- kanata を起動したあとに作った tap と veth からの通信が、横取りされ、許していない宛先が遮断されること（`--interface` のワイルドカードを含む）。
- suspend と restore のあとも同じクライアントとして扱われ、TLS が通ること。
- クライアントを作り直したあと、`POST /v1/placeholders` で同じ値を登録できること。

手順：

1. kanata をノードに一つ起動する（管理 API つき）。CA をゲストの信頼ストアに入れる。
2. 項目 1 と 3 のマシンを、kanata の起動より後に作り、kanata のクライアントとして登録する。ruleset で一つの宛先だけを許し、その宛先にプレースホルダーの差し替えを置く。
3. 許した宛先と許していない宛先に通信し、ゲストが `GET http://proxy.internal/v1/placeholders` でプレースホルダーを読めることを確かめる。
4. マシンを suspend して restore し、同じプレースホルダーで通信が続くことを確かめる。
5. クライアントを消して作り直し、`POST /v1/placeholders` で前の値を登録して、ゲストのプロセスが古い値のまま通信できることを確かめる。

合格の基準：上の三つがすべて成り立ち、拒否が `GET /v1/logs?decision=blocked` で読める。

不合格のとき：横取りが起動後のインターフェースに効かなければ、マシンを作るたびに kanata に通知する仕組みか、kanata の変更が要る（ADR 2）。

### 7. 同時にたくさん restore する

確かめること：同時に restore する数を増やしたときの、ノードの振る舞い。

手順：1 GB のマシンを 30 台 suspend し、1、5、10、30 台を同時に restore する。それぞれで、restore の時間、ホストのメモリの圧力（PSI）、ディスクの読み出しの速さを測る。

合格の基準：合否ではなく、復元の受け付けの制御で一度に戻す数の初期値を決める材料にする。

### 8. Image

確かめること：

- 同じ ext4 の Image から、Firecracker と gVisor の両方を起動できること。
- 子が残っているあいだに、親の thin のボリュームを消せること。
- commit を数十段重ねても、読み書きが遅くならないこと。
- commit した Image から作ったマシンが、元のマシンのプレースホルダーと machine-id を持たないこと。
- init を持たない Docker のイメージを `docker export` で取り込み、最小の init（towa-guest-agent の代わり）を PID 1 にして、両方のランタイムで起動し、tmux と開発用サーバーが動くこと。
- Firecracker のマシンの中で Docker のビルドができ、キャッシュの Volume を別のマシンにつなぎ直してもキャッシュが効くこと。

手順は項目ごとに `08-images.md` に書く。commit の段数の試験では、30 段重ねたボリュームと 1 段のボリュームで `fio` の結果を比べる。

不合格のとき：両方のランタイムで同じ Image を使えなければ、Image をランタイムクラスごとに持つ（ADR 4）。

### 9. kanata：動いているクライアントの secret の割り当てを変える

確かめること：動いているクライアントの `secrets` に割り当てを足したときと外したとき、そのクライアントのプレースホルダーと接続がどうなるか。

手順：項目 6 のクライアントで、別の slot に secret を割り当て、外す。そのたびに、`proxy.internal` から読めるプレースホルダー、既存の接続、既存のプレースホルダーでの通信を確かめる。

合格の基準：合否ではなく、Credential の結びつけと取り消し（ADR 5）の振る舞いを決める材料にする。特に、割り当てを外したときに、既存の接続でも差し替えが止まるかを記録する。

## 順序

項目どうしの依存は次のとおりである。

```text
共通の準備 ─┬─ 1 ─┬─ 2
            │     ├─ 5 ─ 7
            │     └─┐
            └─ 3 ───┴─ 4 ─ 6 ─ 9
                         └─ 8
```

項目 1 と 3 が前提の大半を決めるので、最初にこの二つを行う。

## 進み具合

| 項目 | 結果 | 記録 |
| --- | --- | --- |
| 1 | 合格（時刻はゲストの中で合わせる） | [01-fc-thin-suspend.md](01-fc-thin-suspend.md) |
| 2 | 合格（書き出しの時間のばらつきが課題） | [02-fc-diff-snapshot.md](02-fc-diff-snapshot.md) |
| 3 | 合格（gVisor の overlay の扱いを決め直す） | [03-gvisor-checkpoint.md](03-gvisor-checkpoint.md) |
| 4 | 合格 | [04-coexist.md](04-coexist.md) |
| 5 | 合格（dm-thin の pool の操作を直列にする必要がある） | [05-fork-volume.md](05-fork-volume.md) |
| 6 | 合格 | [06-kanata.md](06-kanata.md) |
| 7 | 20 台の同時の restore が 6.6 秒で終わる | [07-mass-restore.md](07-mass-restore.md) |
| 8 | 合格（towa-guest-agent は自己完結にする、commit で固有の状態を消す） | [08-images.md](08-images.md) |
| 9 | 割り当ての変更は開いている接続にもすぐ効く | [09-kanata-secret-change.md](09-kanata-secret-change.md) |
| 10 | 合格（initramfs の towa-guest-agent、vsock、restore のあとのつなぎ直し） | [10-initramfs-agent.md](10-initramfs-agent.md) |
