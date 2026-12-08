# 項目 8：Image

- 日付：2026-12-08
- 場所と版：[項目 1](01-fc-thin-suspend.md)、[項目 6](06-kanata.md) と同じ。ビルド用のマシンの Docker は 29.1.3（Ubuntu 24.04 の docker.io）
- スクリプト：`poc/18-images.sh`、`poc/01b-builder.sh`、`poc/18b-docker-build.sh`
- 結果：**合格**。ただし towa-guest-agent の作り方と、commit の手順に条件が付く

## 8a：同じ ext4 の Image から二つのランタイムを起動する

項目 1、3、4、6 で、同じ origin の thin のボリューム（`docker export` の tar から作った ext4）から、Firecracker の VM と gVisor のサンドボックスの両方を起動した。
Firecracker はブロックデバイスとして、gVisor はホストでマウントしたディレクトリとして使った。
Image をランタイムクラスごとに持つ必要はない。

## 8b：子が残っているあいだに親の thin のボリュームを消す

origin から A を作って目印を書き、A から B を作ってから A を消した。
B は目印を読め、`e2fsck` でも誤りはなかった。
dm-thin のスナップショットは、親のボリュームに依存しない。

## 8c：commit を 30 段重ねた Image の読み書き

512 MiB のファイルを書いた 1 段目と、そこから 4 MiB ずつ書き足して 29 回スナップショットを重ねた 30 段目を、それぞれ Firecracker の VM で起動し、そのファイルに fio（4 KiB、direct I/O、iodepth 16、10 秒）をかけた。
起動のたびに、その Image の新しいスナップショットを作っている。

| | 1 回目の randread | 1 回目の randwrite | 2 回目の randread | 2 回目の randwrite |
| --- | --- | --- | --- | --- |
| 1 段 | 41,150 IOPS | 58,639 IOPS | 10,448 IOPS | 63,846 IOPS |
| 30 段 | 37,006 IOPS | 7,256 IOPS | 10,037 IOPS | 50,855 IOPS |

- 段の数による一貫した差は見えなかった。2 回目の randread が両方とも 4 分の 1 になったのは、同じ時刻の両方に起きているので、ホストのほかの仕事の影響と考えている。
- 30 段の 1 回目の randwrite だけが極端に低かった。スナップショットの直後の書き込みでは、共有しているブロック（64 KiB）を写してから書く。この費用は 1 段のときにも同じだけかかるはずで、30 段のときだけ低い理由は切り分けていない。
- sagit はほかの仕事も動いている共有のホストで、10 秒の測定ではばらつきが大きい。段の深さによる劣化はないと見てよいが、数字そのものは参考にとどめる。

## 8d：stopped のマシンを commit して、新しいマシンを作る

マシンを起動し、kanata の CA を入れ、プレースホルダーを `/run` に読み込み、目印のファイルを書いてから止めた。
その rootfs の thin のスナップショットを Image にして、新しいマシンを起動した。

| | machine-id | SSH のホスト鍵 | 目印のファイル | `/run` のプレースホルダー | kanata の CA のファイル |
| --- | --- | --- | --- | --- | --- |
| 元のマシン | d941f58e… | aJFMAU6U… | あり | あり | あり |
| そのまま commit した Image から | **同じ** | **同じ** | あり | なし | **残る** |
| 固有の状態を消してから commit した Image から | 新しい | 新しい | あり | なし | なし |

- プレースホルダーは tmpfs にしか書かないので、commit には入らなかった（ADR 4 のとおり）。
- machine-id、SSH のホスト鍵、`update-ca-certificates` が書いた CA のファイルは、ディスクに書かれるので、そのまま commit すると新しいマシンに引き継がれた。PoC の init は「machine-id が空なら作る」なので、空でない machine-id はそのまま使われた。
- commit の前に、ホストで Image をマウントして、machine-id を空にし、ホスト鍵と CA のファイルを消すと、新しいマシンはどれも作り直した。

## 8e：Firecracker の中での Docker のビルドと、キャッシュの Volume

ビルド用の rootfs（PoC のゲストに docker.io を足したもの）から Firecracker の VM を作り、Docker のデータのディレクトリに、空の thin のボリューム（キャッシュの Volume）をつないだ。
ビルドの外への通信は kanata を通し、Docker Hub の宛先だけを許した。

| | Dockerfile の 4 つの手順 | ビルドの時間 |
| --- | --- | --- |
| ビルド用のマシン A（空のキャッシュ） | すべて実行 | 9.9 秒（`sleep 5` を含む） |
| A を消し、同じキャッシュの Volume を新しいマシン B につないで同じビルド | すべて `Using cache` | 0.23 秒 |

- `docker create` と `docker export` で 77 MB の tar を取り出し、`docker inspect` で `Env`（`TOWA_ENV=from-dockerfile`）と `WorkingDir`（`/srv`）を読めた。
- tar から作った ext4 の Image には、ビルドで書いたファイル（`/built`）が入っていた。`/etc/resolv.conf` と `/etc/hosts` は大きさ 0 で、ADR 4 で予想したとおり、起動のたびに書く必要がある。
- `ubuntu:24.04` には `ip` も sshd も入っていない。PoC の init（シェルスクリプト）は `ip` でネットワークを設定するので、この Image ではネットワークを設定できない。

手順の途中で、次の三つが見つかった。

- Docker Hub のイメージ本体の配信元は、この地域では `production.cloudfront.docker.com` で、最初は kanata の許可の規則になく、403 で拒否された。許可に加えると通った。計画の「拒否、イベント、期限つきの許可、再試行」の流れの実例である。
- ゲストのカーネル（Firecracker の CI のもの）には iptables の `raw` テーブルがなく、Docker 29 がビルドのコンテナのブリッジに作る規則を作れずに `RUN` が失敗した。`docker build --network host` にすると通った。ビルド用のマシンでは VM そのものが隔離の境界なので、ブリッジは要らない。
- ゲストのカーネルには nf_tables がないので、ゲストの iptables を legacy の実装に切り替えた。

## ADR への影響

- ADR 4：
  - Image は二つのランタイムで共有できる。親の Image を消しても子は壊れず、commit の段の深さによる劣化も見えない。
  - commit で持ち込まないもののうち、プレースホルダーは tmpfs に書くことで防げた。machine-id、ホスト鍵、CA のファイルはディスクに書かれるので、commit の手順で消す必要がある。towa-node が commit の前に Image をマウントして消すか、towa-guest-agent が「このマシンの最初の起動」を towa から渡されるマシンの ID で判断して作り直すかを、段階 1g で決める。後者のほうが、Image の中の配置（ディストリビューションごとの場所の違い）に依存しない。
  - **towa-guest-agent は、Image の中の道具（`ip`、sshd、シェル）に頼らない、自己完結のバイナリにする**。init を持たない Docker のイメージでは、ネットワークの設定（netlink を直接使う）、`/etc/resolv.conf` と `/etc/hosts` の書き込み、PTY と exec を、towa-guest-agent が自分で行う必要がある。
  - ビルドは `docker build --network host` で行う。ビルド用の Template には、Docker と legacy の iptables を入れる。
- Firecracker のゲストのカーネルは、Firecracker の CI のものでは足りない場面がある（iptables の `raw`、nf_tables）。マシンの中で Docker を使う利用者のために、towa でゲストのカーネルの設定を持つかを、段階 1a で決める。
