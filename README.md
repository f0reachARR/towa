# towa

towa は、エージェント基盤のインフラ層です。
Firecracker（microVM）と gVisor のマシンを、API で貸し出します。
エージェントのオーケストレーションは行いません。
Slack や Web からエージェントを呼ぶ仕組みは、towa の API の上に、上位層として作ります。

この README は、段階 2h までの今の状態で、一台のホストに towa を立てて、マシンを作り、中でコマンドを動かすまでの手順を示します。
設計の全体は [docs/plan.md](docs/plan.md) にあります。

## 構成

| プロセス | 役割 |
| --- | --- |
| `towa-api` | 制御プレーン。HTTP の API と DB（SQLite か PostgreSQL）を持ち、ノードに望む状態を伝える |
| `towa-node` | ノードのデーモン。ホストの上で、マシン（Firecracker と gVisor）を動かす。root で動かす |
| `towa` | CLI |
| `towa-guest-agent` | マシンの中の agent。exec、ファイル、端末を受け持つ。initramfs の `/init` になる |
| `towa-broker` | kanata に、利用者が登録した秘密の値を渡す（任意。egress で使う） |
| `towa-mcp` | AI がマシンを操作するための MCP のサーバー（任意） |

マシンの外向きの通信を制御する場合は、別に kanata（egress のプロキシー）を動かします（[docs/design/egress.md](docs/design/egress.md)）。

## 必要なもの

- **ホスト**：KVM が使える x86_64 の Linux。cgroup v2、device-mapper の thin、netns が使えること。
- **Firecracker**：`firecracker` と `jailer`。
- **gVisor**：`runsc`。
- **ゲストのカーネル**：`images/guest/kernel/build.sh` で作る（コンテナの中でビルドし、`build/guest/kernel/` に出る）。
- **Rust**：`rust-toolchain.toml` のもの。ゲストの agent のために、`x86_64-unknown-linux-musl` のターゲットも要る。
- **Image の取り込み元**：OCI のレジストリ。マシンの Image は、レジストリの Image を取り込んで作る。

Firecracker と gVisor は、どちらか一方だけでも動きます。

## ビルド

```sh
cargo build --release -p towa-api -p towa-node -p towa-cli
# ゲストの agent を /init に持つ initramfs（target/initramfs.cpio.gz）
images/guest/initramfs/build.sh
```

gVisor では、initramfs を作るときにビルドされる `target/x86_64-unknown-linux-musl/release/towa-guest-agent` を、そのまま agent として使います。

## 動かす

### 1. thin pool

towa-node は、マシンのディスクを device-mapper の thin pool に作ります。
運用者が、ブロックサイズ 64 KiB の pool を用意します。
試すだけなら、ループデバイスで作れます。

```sh
truncate -s 64M meta.img; truncate -s 16G data.img
meta=$(losetup -f --show meta.img); data=$(losetup -f --show --direct-io=on data.img)
dmsetup create towa-pool --table "0 $((16*1024*1024*2)) thin-pool $meta $data 128 0"
```

### 2. 鍵と設定

```sh
# データプレーン（exec、ファイル、端末）のトークンに署名する鍵。公開鍵が表示される
towa-api keygen /etc/towa-api/data.key
```

設定の例は、[crates/towa-api/config.example.toml](crates/towa-api/config.example.toml) と [crates/towa-node/config.example.toml](crates/towa-node/config.example.toml) にあります。
最小の形は次のとおりです。

```toml
# /etc/towa-api/towa-api.toml
listen = "127.0.0.1:7400"
database_url = "sqlite:///var/lib/towa-api/towa.db?mode=rwc"
data_signing_key_file = "/etc/towa-api/data.key"
```

```toml
# /etc/towa-node/towa-node.toml
state_dir = "/var/lib/towa-node"
listen = "127.0.0.1:7440"
data_listen = "127.0.0.1:7441"
data_public_keys = ["<towa-api keygen が表示した公開鍵>"]
prefix = "towa"

[capacity]
vcpus = 8          # 動いているマシンの vCPU の合計の上限。vcpu_ratio = 2.0 を足すと、2 倍まで割り当てる（既定は 1）
memory_mib = 8192
disk_gib = 16
machines = 8

[thin]
pool = "towa-pool"

[firecracker]
firecracker = "/opt/towa/bin/firecracker"
jailer = "/opt/towa/bin/jailer"
kernel = "/opt/towa/guest/vmlinux"
initramfs = "/opt/towa/guest/initramfs.cpio.gz"
chroot_base = "/srv/towa/jail"   # kernel と initramfs と同じファイルシステムに置く
log_dir = "/var/log/towa-node/machines"
uid_base = 100000

[gvisor]
runsc = "/opt/towa/bin/runsc"
agent = "/opt/towa/guest/towa-guest-agent"
base_dir = "/srv/towa/gvisor"
log_dir = "/var/log/towa-node/machines"
```

### 3. 起動

```sh
# 最初の運用者とそのトークン（表示される。一度だけ）
TOWA_TOKEN=$(towa-api bootstrap /etc/towa-api/towa-api.toml admin)
export TOWA_TOKEN TOWA_URL=http://127.0.0.1:7400

towa-api serve /etc/towa-api/towa-api.toml &
sudo towa-node /etc/towa-node/towa-node.toml &
```

CLI は、`TOWA_URL` と `TOWA_TOKEN` を環境変数から読みます。

### Docker で動かす

ここまでの手順（thin pool、鍵、設定、起動、ノードの登録）を、一つの特権コンテナの起動で済ませることもできます。
kanata、Firecracker、gVisor、ゲストのカーネルも、同じイメージに入ります。
試すためのもので、ホストの root と同じ権限で動きます（[docs/docker.md](docs/docker.md)）。

```sh
docker buildx build --build-context kanata=../kanata -f docker/Dockerfile -t towa:dev .
docker run -d --name towa --privileged --cgroupns=private --stop-timeout 60 -v towa:/var/lib/towa \
  -p 127.0.0.1:7400:7400 -p 127.0.0.1:7441:7441 -p 127.0.0.1:8090:8090 towa:dev
docker exec towa towa node show n1
```

## マシンを使う

```sh
# ノードを登録し、hello が届くのを待つ
towa node add n1 http://127.0.0.1:7440
towa node show n1

# Image を取り込むレジストリを許し、Project を作って、Image を取り込む
towa registry allow registry.example.com
towa project create demo
towa image import demo registry.example.com/library/ubuntu:24.04 --name ubuntu
towa image list demo            # state が ready になるまで待つ

# Template（Image、ランタイムクラス、大きさ）を作り、そこからマシンを作る
towa template create demo fc --image ubuntu --class firecracker --memory-mib 512 --disk-gib 4
m=$(towa machine create demo --template fc --name first | jq -r .id)
towa machine show $m            # observed.phase が running になるまで待つ

# 中で動かす
towa exec $m -- uname -a
towa shell $m                   # 端末。Ctrl-] で抜けても動き続ける
towa execs $m                   # exec の一覧。ID と stdout_end を towa attach $m ID --offset N に渡して戻る
towa file put $m /tmp/hello < hello.txt
towa file get $m /tmp/hello
towa port-forward $m 8080:3000  # 手元の 127.0.0.1:8080 を、マシンの中の 127.0.0.1:3000 へ（Ctrl-C まで）

# 止める、再開する、消す
towa machine stop $m
towa machine start $m
towa machine suspend $m         # 動いていた状態のまま止め、start で戻る
towa machine rm $m
```

gVisor のマシンは、Template の `--class gvisor` で作ります。
マシンのホスト名は、マシンの名前（名前がなければ ID）です。
止まっているマシンのディスクは、`towa machine commit` で Image にできます。
exec とファイルの書き込みの既定のユーザーは、イメージの設定の `User`（なければ root）です。取り込みや commit の `--user ubuntu` のように指定すると、その Image ではそのユーザーになります。
同じイメージを別の Project で（同じ Project でも）取り込み直すと、ノードはダウンロードせず、ディスクのブロックを分け合います。参照は取り込みのたびにレジストリで解決するので、タグの付け替えは反映されます。
起きたことは、`towa events`（`--follow` で流し続ける）で読めます。
どのコマンドも、`--help` で使い方が出ます。

## 人とトークン

```sh
# 運用者が Principal を作る。応答に、その Principal の最初のトークン（token）が一度だけ載る
towa principal create alice --kind human
towa project member demo alice member     # 役割は viewer、member、admin

# alice は自分のトークンから、範囲を絞ったトークンを作れる
TOWA_TOKEN=<alice のトークン> towa token create --scope machines:read --scope machines:exec --project demo
# ポートの転送だけで、コマンドは動かせないトークン（プレビューの入口などに）
TOWA_TOKEN=<alice のトークン> towa token create --scope machines:read --scope machines:port --project demo
```

- マシンは、作った人（egress の Principal）だけが操作できる個人のマシンになります。ほかの人にも操作させるには、`towa machine share ID bob` か、作るときに `--shared-with-project` を付けます（[docs/design/sharing.md](docs/design/sharing.md)）。
- 上位層のサービスは、利用者から委任を受けたトークンで、利用者として API を呼びます（[docs/design/api.md](docs/design/api.md)）。

## 先の機能

どれも任意で、設定と運用者の登録が要ります。

| 機能 | 中身 | 文書 |
| --- | --- | --- |
| egress | マシンの外向きの通信を kanata に通し、許す宛先、秘密の注入、期限つきの許可を制御する | [egress.md](docs/design/egress.md) |
| towa-broker | 利用者が登録した秘密の値を、本物をマシンに入れずに kanata に渡す | [egress.md](docs/design/egress.md)（towa-broker） |
| マシンのトークン | マシンの中のエージェントが、範囲を絞って子のマシンを作る | [ADR 6](docs/adr/0006-machine-authority-and-broker.md) |
| towa-mcp | AI が MCP で、委任のトークンを使ってマシンを操作する | [mcp.md](docs/design/mcp.md) |
| Webhook | Project のイベントを、署名つきで URL に送る | [webhooks.md](docs/design/webhooks.md) |
| GitHub のログイン | マシンの外で device flow でログインし、マシンの中ではプレースホルダーで使う | [logins.md](docs/design/logins.md) |
| 外の broker への API | マシンの中でのログインを預かる外の broker が、割り当てを確かめる | [broker-api.md](docs/design/broker-api.md) |

## 今の制限

- **TLS**：towa-api の HTTP の API と、towa-node のノードのプロトコルには、まだ TLS がありません。ループバックのアドレスで動かします（段階 4 で足す予定）。
- **ノードの数**：一台のホストでの利用を前提に確かめています。
- **外の OAuth の broker**：マシンの中でのログイン（Claude Code など）を受け持つ broker は、別のリポジトリで作る予定で、まだありません。

## 開発

```sh
scripts/lint.sh                  # fmt、clippy（警告は誤り）、ファイルの長さ
cargo test --workspace           # SQLite で。PostgreSQL も試すなら先に scripts/pg.sh up
scripts/fc-test.sh               # KVM のホストで、Firecracker と gVisor のテスト
TOWA_E2E=2c scripts/e2e-test.sh  # KVM のホストで、段階ごとの e2e（postgres を付けると PostgreSQL）
```

KVM のテストと e2e は、`TOWA_TEST_HOST`（既定は `sagit`）のホストに ssh で送って、root で動かします。

## ライセンス

Apache-2.0。[LICENSE](LICENSE) と [NOTICE](NOTICE) を見てください。
