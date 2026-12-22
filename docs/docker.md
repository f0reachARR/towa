# Docker で一台のホストに towa を立てる

`docker/Dockerfile` は、towa の全部（towa-api、towa-node、CLI、towa-broker、towa-mcp）と kanata、Firecracker、gVisor、ゲストのカーネルと initramfs を一つのイメージにまとめます。
特権コンテナとして一つ動かすと、[README](../README.md) の「動かす」の手順（thin pool、鍵、設定、起動、ノードの登録）を、コンテナの起動が済ませます。
試すため、手元で使うためのもので、本番の運用には向きません（[制限と安全](#制限と安全)）。

## イメージの中身

| 置き場所 | 中身 |
| --- | --- |
| `/opt/towa/bin` | `towa-api`、`towa-node`、`towa`（CLI）、`towa-broker`、`towa-mcp`、`kanata`、`firecracker`、`jailer`、`snapshot-editor`、`runsc`（と `gvisor-bin/`） |
| `/opt/towa/guest` | `initramfs.cpio.gz`、`towa-guest-agent`（gVisor の agent）、`kernel/vmlinux`（ゲストのカーネル） |
| `/opt/towa/entrypoint.sh` | 起動の準備をし、プロセスを見張る |
| `/usr/local/bin/towa` | CLI の包み。`TOWA_TOKEN` がなければ運用者のトークン（`/var/lib/towa/admin.token`）を使う |

版は次のとおりです。

- **Firecracker**：`images/guest/kernel/build.sh` の `FIRECRACKER_VERSION`（今は v1.18.0）。公開されている SHA-256 と、Dockerfile に書いた値の両方で確かめます。
- **gVisor**：日付つきの版（今は `20261207.0`）。gVisor の手順どおり、`gvisor.tar.bz2` を `.sha512` で確かめ、Dockerfile に書いた値とも比べます。
- **ゲストのカーネル**：`images/guest/kernel/build.sh` と同じ版（`KERNEL_VERSION`）、同じ手順（チェックサムの確認、Firecracker の設定に `towa.config` を重ねる、重ねた結果の確認）でビルドします。
- **Rust**：`rust-toolchain.toml` のもの。

## ホストに要るもの

- KVM が使える x86_64 の Linux（Firecracker を使うとき。gVisor だけなら要りません）。
- cgroup v2（`/sys/fs/cgroup` が `cgroup2`）。
- ホストで読み込んだカーネルモジュール：`loop`、`dm_thin_pool`、`nf_tables`（とその `nft_redir`、`nft_nat` など、kanata の横取りに要るもの）、`tun`、`veth`。コンテナの中からは読み込めないので、ホストで `modprobe dm_thin_pool` などをしておきます。
- Docker（BuildKit と buildx）。

device-mapper とループデバイスは、名前空間で分かれていません。
コンテナが作る thin pool と thin のデバイスは、ホストの `dmsetup ls` にも出ます。
同じホストで二つ動かすときや、ホストで別の towa-node が動いているときは、`TOWA_PREFIX` を別々にします（[環境変数](#環境変数)）。

## ビルド

kanata のチェックアウトを、名前つきのビルドコンテキスト `kanata` で渡します。
kanata の本体と、towa-api が使う kanata-policy を、どちらもここからビルドします（kanata のリポジトリは非公開で、ビルドの中からは取得できないため）。
チェックアウトは、`crates/towa-api/Cargo.toml` の `rev` と同じコミットにします。

```sh
docker buildx build --build-context kanata=../kanata -f docker/Dockerfile -t towa:dev .
```

キャッシュのない最初のビルドは、32 コアのホストで、Rust のステージが約 3 分半、ゲストのカーネルのステージが約 2 分でした（二つは並んで動きます）。
cargo のレジストリと target、カーネルのソースの tarball は、BuildKit のキャッシュのマウントに残るので、二回目からは変わったところだけをビルドします。
すでにあるカーネルを使うときは、次のどちらかにします。

- **ビルドの時に渡す**：`images/guest/kernel/build.sh` で作った `build/guest/kernel/` を、名前つきのコンテキスト `guest-kernel` で渡します。カーネルのステージは動きません。

  ```sh
  docker buildx build --build-context kanata=../kanata --build-context guest-kernel=build/guest/kernel \
    -f docker/Dockerfile -t towa:dev .
  ```

- **動かす時に渡す**：`--build-arg KERNEL=none` でカーネルなしのイメージを作り、起動のときに `vmlinux` をマウントします。

  ```sh
  docker buildx build --build-context kanata=../kanata --build-arg KERNEL=none -f docker/Dockerfile -t towa:dev .
  docker run ... -v "$PWD/build/guest/kernel/vmlinux:/opt/towa/guest/kernel/vmlinux:ro" towa:dev
  ```

カーネルがないときは、Firecracker を切って gVisor だけで動きます。

ビルドの引数は、`KERNEL`（`build` か `none`）、`KERNEL_VERSION`、`FIRECRACKER_VERSION`、`FIRECRACKER_SHA256`、`GVISOR_RELEASE`、`GVISOR_SHA512` です。
版を変えるときは、対応するチェックサムも渡します（空にすると、公開されているチェックサムだけで確かめます）。

## 動かす

```sh
docker run -d --name towa --privileged --cgroupns=private --stop-timeout 60 \
  -v towa:/var/lib/towa \
  -p 127.0.0.1:7400:7400 -p 127.0.0.1:7441:7441 -p 127.0.0.1:8090:8090 \
  towa:dev
docker logs -f towa     # "[entrypoint] ready" が出るまで待つ
```

- `--privileged` は外せません。thin pool（`/dev/mapper/control` とループデバイス）、KVM、マシンごとの netns、nftables、cgroup の書き込みに要ります。
- `--cgroupns=private` は、cgroup v2 の Docker の既定と同じですが、明示しておきます。ホストの cgroup の名前空間（`--cgroupns=host`）や PID の名前空間（`--pid=host`）では、止めるときにホストのプロセスを殺しうるので、起動を断ります。エントリーポイントは、コンテナの cgroup の中で、自分を含むすべてのプロセスを子の cgroup（`init`）に移し、memory、cpu、pids をマシンの cgroup に渡せるようにします。
- `--stop-timeout` は、止めるときの片付け（プロセスを止め、マシンを殺し、マウントを外し、thin のデバイスと pool とループデバイスを消す）の時間です。

ポートは次の三つです。
どれも TLS を持たないので、ホストのループバック（`127.0.0.1`）にだけ公開します。

| ポート | 中身 |
| --- | --- |
| 7400 | towa-api の HTTP の API。towa-api はループバックでしか待ち受けないので、コンテナの中の socat が 0.0.0.0:7400 から 127.0.0.1:17400 に渡す |
| 7441 | towa-node のデータプレーン（exec、ファイル、端末）。towa-api が CLI に教える宛先は `TOWA_DATA_ENDPOINT`（既定は `http://127.0.0.1:7441`）で、コンテナの中でもそのポートで待ち受ける。ホストにも同じ番号で公開すると、ホストの CLI からもコンテナの中の CLI からも、同じ宛先で届く |
| 8090 | towa-mcp |

ノードのプロトコル（7440）は認証を持たないので、コンテナの中のループバックだけで待ち受け、公開しません。

### 最初の起動で起きること

`/var/lib/towa`（ボリューム）が空のときは、エントリーポイントが次を行います。

1. thin pool を作る。ボリュームの `pool/meta.img` と `pool/data.img`（`TOWA_POOL_SIZE_GIB`、既定 32 GiB の疎なファイル）をループデバイスにし、ブロックサイズ 64 KiB の pool `<TOWA_PREFIX>-pool` にする。
2. 鍵を作る。データプレーンのトークンの署名鍵（`keys/data.key`）と、towa-broker が値を封じる鍵（`keys/credential.key`）。
3. 設定を書く。`etc/` の `towa-api.toml`、`towa-node.toml`、`kanata.toml`、`towa-broker.toml`、`towa-mcp.toml`。
4. 最初の運用者（`TOWA_ADMIN_NAME`、既定 `admin`）を作り、トークンを `admin.token`（0600）に書き、ログに一度だけ出す。`admin.token` を失うと、DB にはすでに運用者がいるので作り直せず、起動を断ります。運用者のトークンを、このファイルに書き戻してから起動します。
5. プロセスを起動し、ノード（`TOWA_NODE_NAME`、既定 `n1`）を登録し、towa-broker を指す secret source（`towa`）を登録する。ノードと secret source は、ないときに限り、どの起動でも登録します。

何も許しません。
レジストリ、ruleset、profile は登録されないので、使う前に運用者が登録します。

### トークンを取る

```sh
docker exec towa cat /var/lib/towa/admin.token
```

コンテナの中の `towa` は、このトークンを自分で読みます。
ホストの CLI を使うときは、次のようにします。

```sh
export TOWA_URL=http://127.0.0.1:7400 TOWA_TOKEN=$(docker exec towa cat /var/lib/towa/admin.token)
```

## マシンを使う

README の「マシンを使う」と同じ流れを、コンテナの中の CLI で行います。
ノードの登録は、最初の起動で済んでいます。

```sh
alias towa='docker exec -i towa towa'

# Image を取り込むレジストリを許し、Project を作って、Image を取り込む
towa registry allow docker.io
towa project create demo
towa image import demo docker.io/library/ubuntu:24.04 --name ubuntu
towa image list demo            # state が ready になるまで待つ

# Firecracker と gVisor の Template を作り、マシンを作る
towa template create demo fc --image ubuntu --class firecracker --memory-mib 512 --disk-gib 4
towa template create demo gv --image ubuntu --class gvisor --memory-mib 512 --disk-gib 4
m=$(towa machine create demo --template fc --name first | jq -r .id)
towa machine show $m            # observed.phase が running になるまで待つ

towa exec $m -- uname -a
docker exec -it towa towa shell $m   # 端末には -t が要る
```

`towa file put` などで標準入力を渡すときは、`docker exec -i` にします（上の alias）。
towa-node が平文の HTTP で取り込むのは、`127.0.0.1` と `localhost` のレジストリだけです。
コンテナの中の `127.0.0.1` はコンテナ自身なので、ホストのループバックで動くレジストリには届きません。
手元のレジストリを使うときは、レジストリのコンテナを towa のコンテナの netns に入れます（`docker run --network container:towa -e REGISTRY_HTTP_ADDR=127.0.0.1:5000 registry:2`）。
すると、`127.0.0.1:5000/...` で取り込めます。

## 任意の機能

egress、towa-broker、towa-mcp は既定で動いています。
Webhook、ログイン、外の broker への API は、環境変数で設定を変えて使います。

### egress

kanata が、コンテナの中で、マネージドモードで動きます。
towa-node は起動のときに `kanata nft-rules` の規則をコンテナの netns に入れ、マシンの外向きの通信をすべて kanata に向けます。
kanata の待ち受けは 0.0.0.0 ですが、エントリーポイントの nftables の表（`inet <TOWA_PREFIX>-guard`）が、マシンのリンクとループバック以外から kanata のポートに来たものを落とします。
kanata の要求のログは標準出力（`[kanata]` の行）に出ます。

マシンを egress にするのは、[README](../README.md) と [egress.md](design/egress.md) のとおりです。
許す宛先を一つ持つ例は次のとおりです。

```sh
cat > /tmp/web.toml <<'TOML'
[[allow]]
hosts = ["example.com"]
TOML
echo '{"rulesets": ["web"]}' > /tmp/web.json
docker cp /tmp/web.toml towa:/tmp/web.toml; docker cp /tmp/web.json towa:/tmp/web.json
towa egress put rulesets web /tmp/web.toml
towa egress put profiles web /tmp/web.json
towa project default-profile demo web
towa template create demo net --image ubuntu --class gvisor --memory-mib 512 --disk-gib 4 --network egress
```

### towa-broker

towa-broker は、コンテナの中の Unix ソケット（`/run/towa/broker.sock`）で kanata に答えます。
最初の起動で、それを指す `grpc` の secret source（名前は `TOWA_BROKER_SOURCE`、既定 `towa`）を登録します。
利用者は `towa credential store` で値を登録できます（[egress.md](design/egress.md#towa-broker段階-2a)）。

マシンに自分のトークンを持たせる（[ADR 6](adr/0006-machine-authority-and-broker.md)）ときは、`TOWA_MACHINE_TOKEN_SLOT`（`towa.token` など）を渡し、その ruleset と slot を運用者が登録します。
マシンの中から towa-mcp を呼ぶには、kanata が towa-mcp に届く必要があります。
`TOWA_KANATA_CONNECT_TO=towa-mcp.internal:80=127.0.0.1:8090`、`TOWA_KANATA_PRIVATE_ALLOW=127.0.0.1/32`、`TOWA_MCP_ALLOWED_HOSTS=localhost,127.0.0.1,::1,towa-mcp.internal` を渡し、ruleset で `towa-mcp.internal` を許します（`scripts/e2e/2c.sh` が同じ形で試しています）。

### towa-mcp

`http://127.0.0.1:8090/mcp` で待ち受けます。
MCP のクライアントは、要求ごとに `Authorization: Bearer <トークン>` を送ります（[mcp.md](design/mcp.md)）。
受け付ける `Host` は `TOWA_MCP_ALLOWED_HOSTS` です。

### Webhook

`towa webhook create` で使えます（[webhooks.md](design/webhooks.md)）。
送り先が内部のアドレス（ループバック、プライベート）のときは、`TOWA_WEBHOOKS_ALLOW_PRIVATE=1` が要ります。
コンテナから見たループバックはコンテナ自身です。

### GitHub のログイン

`towa oauth-app put` と `towa credential login` で使えます（[logins.md](design/logins.md)）。
OAuth App の宛先を `http://` にできるのは、`TOWA_LOGINS_ALLOW_HTTP=1` のときだけです（試験用）。

### 外の broker への API

`TOWA_SOURCE_API_LISTEN` を渡すと待ち受けます（[broker-api.md](design/broker-api.md)）。

- `unix:/run/towa/source.sock`：同じコンテナの中の broker から。
- `tcp:0.0.0.0:7443`：ほかから。`TOWA_SOURCE_API_TLS_CERT`、`TOWA_SOURCE_API_TLS_KEY`、`TOWA_SOURCE_API_TLS_CLIENT_CA`（mTLS）も渡し、ファイルはボリュームかマウントに置きます。ポートの公開（`-p`）は別に要ります。

## 環境変数

| 変数 | 既定 | 中身 |
| --- | --- | --- |
| `TOWA_PREFIX` | `towa` | ホスト全体で使う名前（dm のデバイス、netns、cgroup）の接頭辞。同じホストの towa ごとに別にする |
| `TOWA_POOL` | `<TOWA_PREFIX>-pool` | thin pool の dm の名前 |
| `TOWA_POOL_SIZE_GIB` | `32` | pool のデータのファイルの大きさ（疎）。増やすと次の起動で pool が大きくなる。減らせない |
| `TOWA_POOL_META_MIB` | `128` | pool のメタデータのファイルの大きさ（最初の起動だけ） |
| `TOWA_DATABASE_URL` | ボリュームの SQLite | `postgres://...` で PostgreSQL。towa-api と towa-broker が使う |
| `TOWA_DATA_ENDPOINT` | `http://127.0.0.1:7441` | towa-api が CLI に教えるデータプレーンの宛先。ポートを省けない。データプレーンは、コンテナの中でもこのポートで待ち受ける |
| `TOWA_ADMIN_NAME` | `admin` | 最初の運用者の名前 |
| `TOWA_NODE_NAME` | `n1` | 登録するノードの名前 |
| `TOWA_FIRECRACKER` | `auto` | `auto` は `/dev/kvm` とカーネルがあれば使う。`1` で必須、`0` で使わない |
| `TOWA_GVISOR` | `1` | gVisor を使うか |
| `TOWA_KERNEL` | `/opt/towa/guest/kernel/vmlinux` | ゲストのカーネル。起動のたびにボリュームに写す（jail が hard link するため） |
| `TOWA_CAPACITY_VCPUS` | CPU の数 | ノードの容量 |
| `TOWA_CAPACITY_VCPU_RATIO` | `1.0` | 動いているマシンの vCPU の合計を、`TOWA_CAPACITY_VCPUS` の何倍まで認めるか（1 から 64） |
| `TOWA_CAPACITY_MEMORY_MIB` | メモリの半分 | ノードの容量 |
| `TOWA_CAPACITY_DISK_GIB` | `TOWA_POOL_SIZE_GIB` | ノードの容量 |
| `TOWA_CAPACITY_MACHINES` | `16` | ノードの容量 |
| `TOWA_POOL_MIN_FREE_PERCENT` | `10` | pool のデータかメタデータの残りがこの割合を下回ると、新しいマシン、Image、suspend を断る（0 から 90） |
| `TOWA_UID_BASE` | `100000` | Firecracker の jailer の uid の始まり |
| `TOWA_LINK_PREFIX` | `tw` | マシンのホスト側のリンクの名前の接頭辞 |
| `TOWA_EGRESS` | `1` | kanata を動かし、egress を使えるようにする |
| `TOWA_KANATA_CONNECT_TO` | なし | kanata の `upstream.connect_to`（カンマ区切り） |
| `TOWA_KANATA_PRIVATE_ALLOW` | なし | kanata の `private.allow`（カンマ区切り） |
| `TOWA_BROKER` | `1` | towa-broker を動かし、towa-api に `[broker]` を書く |
| `TOWA_BROKER_SOURCE` | `towa` | towa-broker の secret source の名前 |
| `TOWA_MACHINE_TOKEN_SLOT` | なし | towa-api の `broker.machine_token_slot` |
| `TOWA_MCP` | `1` | towa-mcp を動かす |
| `TOWA_MCP_ALLOWED_HOSTS` | `localhost,127.0.0.1,::1` | towa-mcp が受け付ける `Host` |
| `TOWA_WEBHOOKS_ALLOW_PRIVATE` | `0` | towa-api の `webhooks.allow_private` |
| `TOWA_LOGINS_ALLOW_HTTP` | `0` | towa-api の `logins.allow_http` |
| `TOWA_SOURCE_API_LISTEN` | なし | towa-api の `source_api.listen` |
| `TOWA_SOURCE_API_TLS_CERT`、`TOWA_SOURCE_API_TLS_KEY`、`TOWA_SOURCE_API_TLS_CLIENT_CA` | なし | `source_api.tls` |

設定のファイル（0600）は、起動のたびに環境変数から書き直します。
ファイルの一行目（`# Written by the entrypoint ...`）を消すと、そのファイルはそれ以後書き直されず、手で書いた中身が使われます。

## 止める、再び起動する

`docker stop` で、エントリーポイントがプロセスを止め、マシンを殺し、thin のデバイスと pool とループデバイスを消します。
マシンはコンテナと一緒に止まります。

状態はボリュームに残ります。
DB、鍵、設定、kanata の CA、towa-node の状態、pool のファイル（マシンのディスクと Image）です。
SQLite の DB（`api/towa.db`）は先行書き込みログ（WAL）で書くので、横に `towa.db-wal` と `towa.db-shm` ができます。
towa-api が書いている間も towa-broker が読めるようにするためで、WAL の索引は共有メモリなので、ボリュームはローカルのファイルシステムに置きます（NFS などは不可）。
DB を写すときは三つのファイルを一緒に写すか、止めてから写します。
次の起動では、同じファイルから pool を作り直し、towa-node が記録しているマシンを調べます。
動いているはずのマシンは、towa-node がディスクから起動し直します（中のプロセスとメモリは失われます）。

`docker kill` やホストの停止など、片付けなしで止まったときは、pool とループデバイスがホストに残ります。
次の起動で、エントリーポイントはそれがこのボリュームのもの（pool の下のデバイスがこのボリュームのファイルのループデバイス）であることを確かめてから消し、作り直します。
同じ名前の dm のデバイスがほかのものなら、起動を断ります。
一つのボリュームを使えるのは一つのコンテナだけで、二つ目は起動を断ります（ボリュームの `.lock` のロック）。
ボリュームを消す前に一度起動して止めるか、`dmsetup ls` と `losetup -a` で残ったものを消します。

## 制限と安全

- **特権コンテナはホストの root と同じです**。コンテナの中で動くもの（towa-node、towa-api、そこに届く人）は、ホストを自由にできます。信頼できるホストで、試すために使います。
- **TLS がありません**。towa-api、データプレーン、towa-mcp は平文の HTTP です。ポートはホストの `127.0.0.1` にだけ公開します。`-p 7400:7400` のように公開すると、ネットワークの誰でもトークンを盗み見られます。同じ Docker のネットワークのほかのコンテナからも、コンテナのアドレスでこれらのポートに届きます。
- **本番向けではありません**。プロセスは一つのコンテナで、どれかが終わるとコンテナが終わります（再起動は Docker の `--restart` に任せます）。ノードは一つだけです。
- **ホストの udev**：pool と thin のデバイスは、ホストの udev にも見えます。ホストが新しいブロックデバイスを自動でマウントする設定のとき（デスクトップなど）は、避けてください。
