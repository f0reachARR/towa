# 4. 環境構築済みのディスクを Image として保存し、使い回せるようにする

- 状態：承認（2026-12-08 に改訂。設計レビューの指摘を反映した。末尾の「改訂の記録」）
- 日付：2026-12-08

## 背景

エージェントにマシンを貸すたびに、言語の処理系や依存パッケージを入れ直すと、起動のたびに数分かかる。
Docker のように、環境を一度作ったら、その結果を元にしてマシンを何台でも作れるようにしたい。

[ADR 1](0001-disk-model.md) で、ディスクはすべて CoW の層に置くと決めた。
この層では、あるディスクを元に新しいディスクを作る操作が、大きさによらず短い時間で終わる。
そのため、「マシンのディスクを保存して、次のマシンの元にする」ことは、ディスクの複製と同じ費用で実現できる。

環境を使い回す方法には、似ているが性質の違うものが二つある。

- **ディスクだけを保存する**：コールドブートから始まる。メモリを含まないので、ランタイムの版や CPU の機能に縛られない。
- **メモリも含めて保存する**（Checkpoint）：開発用サーバーなどが起動した状態から始まる。作ったランタイムと、指紋の合うノードでしか戻せない。

この ADR は前者を扱う。
後者は ADR 1 の Checkpoint のままとする。

## 決定

### Image という資源を置く

**Image** は、変更しないディスクの内容である。
Template は Image を参照し、ランタイムクラスと既定の大きさを足したものとする（ADR 1 で「Template のディスク」と呼んでいたものは、Image のディスクになる）。

- Image は Project に属する。ほかの Project に使わせる仕組みは、当面作らない（2026-12-12 の改訂の記録）。
- Image は親の Image を記録する。どこから作ったか（OCI イメージ、どのマシン、誰が）も記録する。
- 人が読む名前（タグ）は別名にし、別の Image に付け替えられる。マシンは作成のときに Image の ID に解決し、タグの付け替えの影響を受けない。
- Image は、割り当て量の「ディスク」に数える。

Template は、Image の代わりに Checkpoint を元にすることもできる。
その場合はランタイムクラスが Checkpoint のものに固定され、指紋の合うノードにだけ置ける。

### Image の作り方

1. **OCI イメージからの取り込み**：レジストリから取り込み、ext4 のディスクにして CoW の層の元にする。
2. **ファイルシステムの tar からの取り込み**：`docker export` の出力のような tar を受け取り、同じく ext4 のディスクにする。
3. **マシンからの commit**：stopped のマシンの rootfs から作る。CoW のスナップショットなので、短い時間で終わる。
4. **ビルド**：Dockerfile を Docker でビルドし、2 の取り込みで Image にする（次の節）。

1 と 2 は、どちらも「ファイルシステムの層を一つの ext4 にする」処理で、ノードの同じ部品で行う。
sandstorm の `node/images.rs` が、Docker なしでレジストリから取り込んで ext4 を作る実装を持っているので、これを出発点にする。
ただし、この実装はプライベートなレジストリに対応しておらず、tar を展開するときに拡張属性（`security.capability` などのファイルの capability）を落とす。`ping` や `newuidmap` が動かなくなるので、拡張属性を保つ処理と、レジストリの認証を足す。

commit は stopped のマシンだけに許す。
動いているマシンのファイルシステムを止める（fsfreeze）にはゲストの協力が要るが、ゲストの報告は信用できないため、最初の版では扱わない。

### ビルドは Dockerfile と Docker で行う

ビルドの書式は Dockerfile とし、ビルドそのものは Docker（BuildKit）に任せる。
手順の解釈、手順ごとのキャッシュ、マルチステージのビルドを自前で作らずに済み、利用者は書き慣れた書式をそのまま使える。

ビルドは、ホストの Docker ではなく、towa のマシン（ビルド用のマシン）の中で行う。
Dockerfile の `RUN` は利用者の任意のコードであり、ホストの Docker で動かすと、ホストの root 権限の近くで隔離なしに実行されるためである。
ビルド用のマシンの中で Docker を動かすので、ビルド用のマシンは Firecracker で作る（gVisor の中の Docker は制約が多い）。

手順は次のとおりである。

1. towa-build が、Docker を入れたビルド用の Template からマシンを作る。
2. マシンの中で `docker build` を行い、できたイメージから `docker create` でコンテナを作って、`docker export` で tar にする。`docker inspect` でイメージの設定（`Env`、`WorkingDir`、`User`、`Cmd`、`Entrypoint`）も読む。
3. towa-build が tar を towa の API で取り込み、イメージの設定を Image の属性として記録する。
4. ビルド用のマシンを消す。

PoC では、Firecracker の CI のゲストのカーネルに iptables の `raw` テーブルと nf_tables がなく、ブリッジのネットワークで Docker 29 の `RUN` が失敗したので、BuildKit を使わない古いビルダーと `--network host` で回避した。
towa は、chloe で使っていたゲストのカーネルの設定（nf_tables、`IP_NF_RAW`、overlayfs、bridge、Landlock を含む）を段階 1a から使うので、ビルドは BuildKit の既定のネットワークのまま行う。
BuildKit で `--network host` を使うには `network.host` の entitlement を明示的に許す必要があり、この回避に頼らずに済む。

ビルドの外への通信も、ほかのマシンと同じく kanata を通る。
プライベートなレジストリの資格情報は、[ADR 5](0005-principal-egress.md) の Credential としてプレースホルダーで渡す。

Docker のレイヤーのキャッシュは、ビルド用のマシンにつなぐ Volume に置き、Project ごとに分ける。
キャッシュを Project のあいだで共有すると、ある Project のビルドが作ったレイヤーを、別の Project のビルドが使ってしまうためである。
Volume は一度に一台のマシンにしかつなげないので、一つのキャッシュを使うビルドは同時に一つになる。

towa-build は、towa-mcp と同じく、API だけを呼ぶ別の部品として towa のリポジトリに置く。
towa の API が持つのは、tar の取り込みと commit だけである。
ビルダーを制御プレーンの中に入れると、ビルドの段取りが制御プレーンの関心になり、一枚岩の制御プレーン（[教訓 1](../lessons-from-chloe.md#1-入口と制御プレーンが一つのクレートに混ざっている)）に戻るためである。

### Docker のイメージとマシンの違い

`docker export` が出すのはファイルシステムだけで、Docker のイメージの設定は含まない。
また、Docker のイメージは一つのプロセスを動かす前提で作られており、init もカーネルも持たない。
そこで、Docker から作った Image を次のように扱う。

- マシンの PID 1 は towa-guest-agent とする（渡し方は次の節）。towa-guest-agent は、Image の中の道具（`ip`、sshd、シェル）に頼らない自己完結のバイナリにし、ネットワークの設定（netlink を直接使う）、PTY、exec を自分で行う。`ubuntu:24.04` のような Docker のイメージには `ip` も sshd も入っていないためである。systemd を持つ Image では、towa-guest-agent が準備を終えたあとに systemd を起動するように Template で選べる。
- `Env`、`WorkingDir`、`User` は、exec と PTY セッションの既定の値にする。
- `Cmd` と `Entrypoint` は記録するが、最初の版では起動のときに実行しない。マシンはコーディングエージェントの作業場所であって、一つのサービスを動かす箱ではないためである。
- `/etc/hosts`、`/etc/resolv.conf`、`/etc/hostname` は、Docker がコンテナの実行時に差し込むもので、tar の中の内容は使えない。towa-guest-agent が起動のたびに書く。

### towa-guest-agent の渡し方と通信路

towa-guest-agent は Image に入れず、ノードが版ごとに持つバイナリを渡す。
渡し方は、次の二つの条件を満たす必要がある。

- Linux のカーネルは root のデバイスから init を探すので、Image に手を入れずに別のドライブのバイナリを PID 1 にすることはできない。
- suspend したマシンは、動いている towa-guest-agent のバイナリのページを、必要になったときにディスクから読む。restore のときに渡す先を新しい版にすり替えると、動いているプロセスが別のバイナリのページを読んで壊れる。

そこで、ランタイムごとに次のようにする。

- **Firecracker**：towa-guest-agent を initramfs に入れ、`/boot-source` の `initrd_path` で渡す。towa-guest-agent は initramfs の中で起動し、Image（`/dev/vda`）をマウントして、自分と `/run` を残したまま `switch_root` する。バイナリはゲストのメモリの中にあるので、Image を変えず、スナップショットにもそのまま含まれる。restore のあとも、suspend したときの版が動き続ける。
- **gVisor**：ノードは版（バイナリのハッシュ）ごとに不変のパス（設定の `base_dir` の下の `agents/<hash>/towa-guest-agent`）にバイナリを置く。OCI の spec で `/run` を tmpfs としてマウントし、その下の `/run/towa/agent` にこのパスを読み込み専用で bind mount して PID 1 にする。suspend のイメージと Checkpoint に `<hash>` を記録し、restore では同じ版を bind mount する。

towa-node と towa-guest-agent の通信路は、Firecracker では vsock、gVisor では Unix ソケットにする。gVisor のソケットは、マシンごとの小さな tmpfs を `/run/towa/io` に bind mount し、その中に towa-guest-agent が作る（`agent.sock`。runsc の `--host-uds=create` で、ホストからつなげる）。
vsock のホスト側は Unix ソケットとして見えるので、towa-node はどちらも同じストリームとして扱える。
ゲストの中の TCP（sandstorm は 8888 番）は、ゲストの中のファイアウォールの操作やポートの衝突に弱いので使わない。

### towa-guest-agent が起動のたびに用意するもの

towa-guest-agent は、Image の中身に頼らずに、次を `/run` の下に用意する。
`/run` は tmpfs なので、どれも commit には入らない。

- **ネットワークと名前解決**：インターフェースとルートを netlink で設定し、`/etc/resolv.conf`、`/etc/hosts`、`/etc/hostname` を書く。kanata の `proxy.internal` は、kanata の fake-ip の DNS で解決した宛先でないと `direct-ip` で拒否されるので、`/etc/resolv.conf` を書いてから kanata に問い合わせる。
- **CA のバンドル**：Image の信頼ストアと kanata の CA を合わせたバンドルを `/run` に作り、既知のパスに bind mount する。最小の Image には `update-ca-certificates` がなく、Node.js、Python（certifi）、Rust の一部のツールは OS の信頼ストアを見ないので、exec と Session の環境に `SSL_CERT_FILE`、`NODE_EXTRA_CA_CERTS`、`REQUESTS_CA_BUNDLE` などを付ける。
- **ファイルの形のプレースホルダー**：`~/.docker/config.json`、`/etc/apt/auth.conf.d/`、`.npmrc` のように、資格情報を決まったパスのファイルから読む道具のために、プレースホルダーを書いたファイルを `/run` に作り、そのパスに読み込み専用で bind mount する。rootfs に直接書くと commit に入る。
- **restore のフック**：restore の直後に、時刻を合わせ、kanata のプレースホルダーを読み直し、上位層とマシンの中のプロセスに「restore した」ことを知らせる手段（ファイル、シグナル、イベント）を持つ。フォークと Checkpoint から作ったマシンは、ユーザー空間の乱数の状態（OpenSSL、Python の random など）を親と共有する。カーネルの乱数は Firecracker の VMGenID で作り直されるが、ユーザー空間の状態は towa からは作り直せないので、このフックで知らせ、作り直しは上位層とプロセスの責任とする。

### commit で持ち込まないもの

ゲストのディスクには、そのマシンに固有の状態が残る。
これを Image に焼き込むと、そこから作ったすべてのマシンが同じ状態を共有してしまう。

- **プレースホルダー**：kanata のクライアントに結びついていて、新しいマシンでは使えない。towa-guest-agent は、プレースホルダーをディスクではなく tmpfs（`/run` の下）にだけ書く。
- **towa-guest-agent 自体**：Image に入れると、その Image から作ったマシンが古い版に縛られる。上の節のとおり、initramfs か bind mount で渡し、Image には含めない。
- **kanata の CA**：鍵を入れ替えると、焼き込んだ Image がすべて使えなくなる。上の節のとおり、起動のたびに towa-guest-agent が `/run` にバンドルを作る。
- **machine-id、SSH のホスト鍵、ディスクに書いた CA のファイル**：そのまま commit すると新しいマシンに引き継がれる（PoC の[項目 8](../design/poc/08-images.md)）。towa-guest-agent は、towa から渡されるマシンの ID と、ディスクに記録した前回のマシンの ID が違えば、「このマシンの最初の起動」としてこれらを作り直す。Image の中の配置（ディストリビューションごとの場所の違い）に、towa-node が依存しないためである。
- **利用者が自分で入力した資格情報**：towa は見分けられない。Image を Project の外に出す経路は当面作らない（2026-12-12 の改訂の記録）。作るときは、出す操作を明示的にし、出どころを記録して、出す者の判断とする。

## 結果

- Image は Project の割り当て量を消費する。使われなくなった Image を消す期限やポリシーが要る。
- ビルダーは API だけを呼ぶので、上位層が独自のビルドの仕組みを作ることもできる。tar を作れれば、Docker 以外のビルドの道具も使える。
- ビルドは Docker と、Docker を入れたビルド用の Template に依存する。
- Image は、最初の版ではノードを越えない。ノードのあいだで運ぶには、OCI のアーティファクトとしてレジストリに書き出す（段階 4）。内容のダイジェストは、書き出すときに計算する。
- ビルドのたびにビルド用のマシンを起動し、Docker のキャッシュの Volume をつなぐ。ビルドの開始までの時間は、マシンの起動の時間だけ延びる。

## 段階 0 の結果

[PoC の記録](../design/poc/README.md)の項目 8 で、次を確かめた。

- 同じ ext4 の Image から、Firecracker と gVisor の両方を起動できた。Image をランタイムクラスごとに持つ必要はない。
- ただし、Firecracker のマシンから commit で作る Image は、テナントがブロックを直接書けたファイルシステムである。gVisor のマシンでは、ホストのカーネルがそれをマウントする。commit の出所で分ける条件（gVisor で使う前に検査するか、使わせないか）を、commit を作る段階 1c で決める。
- 子が残っているあいだに親の thin のボリュームを消しても、子は壊れなかった。commit を 30 段重ねても、読み書きの一貫した劣化は見えなかった。
- プレースホルダーは tmpfs にだけ書くので、commit に入らなかった。machine-id、ホスト鍵、CA のファイルは入ったので、上の決定のとおり towa-guest-agent が作り直す。
- Firecracker のマシンの中で、kanata を通して Docker のビルドができた。キャッシュの Volume を別のビルド用のマシンにつなぎ直すと、すべての手順でキャッシュが効いた（9.9 秒が 0.23 秒）。`docker inspect` の設定と `docker export` の tar から Image を作れた。
- 試していないこと：towa-guest-agent を PID 1 にした、init を持たない Docker のイメージの起動（PoC の init はシェルスクリプトで、`ip` のないイメージではネットワークを設定できなかった）。段階 1a で towa-guest-agent を作ってから確かめる。

## 改訂の記録

2026-12-12、Image をほかの Project に使わせる仕組み（決定の「持ち主が明示的に共有する」）を、当面作らないことにした。Template は同じ Project の Image とタグだけを指す。

- **中身を信頼できない**：commit の Image には、マシンの中で起きたことが残る。利用者が打った資格情報、作業中のリポジトリ、共有のマシンで一覧の人が仕込んだファイル（[マシンを操作できる人](../design/sharing.md#防がないこと)）である。towa はこれを見分けられず、Project の外に出すと、受け取る側は出どころの分からない中身からマシンを作ることになる。
- **Project をまたぐ参照**：消す権利（ほかの Project の Template が使っている Image を消せるか）、Project を消すときの連鎖、割り当て量をどちらに数えるか、タグを付け替えるとほかの Project の次のマシンの中身が変わること、共有をやめても作られた子を取り返せないことを、どれも決める必要がある。
- **`guest_written`**：Firecracker から commit した Image は、共有しても gVisor で使えないままである。
- 必要になったときは、API で直接共有するより先に、段階 4 の OCI のアーティファクトとしての書き出しと取り込み直しを検討する。アクセスの確かめはレジストリが受け持ち、digest で指すので中身が変わらず、ノードも越えられる。書き出しをゲストの中で tar にすれば、取り込み直しでホストが ext4 を作り直すので、`guest_written` も正当に外せる。
- 同じ日に入れた、同じ中身の取り込みがブロックを分け合う仕組み（次の項目）は、これとは別で、Project をまたいだまま残す。API からは Project ごとの別々の Image に見え、ほかの Project の Image を指せるようになるわけではない。

2026-12-12、同じ中身の取り込みが、ノードのディスクのブロックを分け合うようにした。

- **分け合う単位**：OCI のイメージの取り込みは、取り込み元が今指している manifest（プラットフォームのもの）の digest に、レジストリとリポジトリ、プラットフォーム、ext4 の作り方の版を合わせた鍵を、できたディスクに記録する。同じ鍵の取り込みは、Image の ID と Project によらず、記録したディスクの thin のスナップショットとして Image を作り、ダウンロードも ext4 への変換もしない。元のディスクはノードが digest を確かめた blob から作ったもので、マシンはそのスナップショットにしか書かないので、ほかの Project の取り込みが作ったディスクでも中身は同じである。
- **Image ごとのディスク**：分け合っても、Image はそれぞれ自分のディスクを持つ。ブロックは thin のプールが数え、どのディスクも使わなくなったときに空く（段階 0 の結果の「親のボリュームを消しても子は壊れない」）。そのため、Image を消すときに同じ中身のほかの Image を数える必要はなく、Image の削除と `DELETING` の扱いは変えていない。Image の大きさ（`size_bytes`）は、分け合っていても元の Image と同じ値を報告する。
- **取り込みのたびにレジストリに聞く**：鍵は、参照をレジストリで manifest に解決してから決め、ext4 はその digest で取りに行く。参照の文字列を鍵にすると、付け替えたタグに古い中身を返すうえ、manifest を取れることが、その取り込みがそのイメージを取れることの唯一の確かめだからである（プライベートなレジストリの資格情報を足すと、取れない Project にも中身を渡すことになる）。同じ理由で、鍵にはリポジトリを入れる。digest だけを鍵にすると、manifest の中身を知っている者が、自分のレジストリから同じ manifest を出すだけで、元のリポジトリに一度も聞かずに中身を得られる。同じ中身でも、リポジトリが違えば分け合わない。
- **分け合わないもの**：commit の Image（中身から決まる名前がなく、ゲストが書いたブロックを含みうる）と、試験用の `file://` の取り込み（同じパスの中身が変わりうる）。この変更より前に取り込んだ Image も、鍵を記録していないので元にならない。unpack や ext4 の作り方を変えたときは版を上げ、古い作り方の Image を新しい取り込みの元にしない。
- **元のディスクが見つからないとき**：ノードの記録にはあるのにプールから消えたディスク（記録を消す前に止まった削除）を元にしようとして失敗したときは、取り込みを失敗させず、ダウンロードからやり直す。
- **同時の取り込み**：同じ鍵の取り込みと削除は、ノードの中で一つずつ行う。後から来た取り込みは、先の取り込みを待ってから、そのスナップショットを作る。スナップショットの元のディスクが、作っている最中に消えることもない。
- **防がないこと**：同じ中身が既にノードにあると、取り込みはすぐ終わる。取り込みにかかった時間から、ほかの Project が同じイメージを取り込んでいることが分かる。
- ノードを越えては分け合わない。ただし、towa-api は今、取り込みをすべて同じノード（報告のあるノードのうち最初に登録したもの）に置くので、同じ中身はノードの上で一つにまとまる。

2026-12-10、段階 1g の実装で次を決めた。

- **ゲストがブロックを書いたディスクの扱い**（段階 0 の結果に残していた条件）：Firecracker のマシンから commit した Image と、その子孫には、ゲストがディスクのブロックを直接書いた印（`guest_written`）を付ける。印のある Image は、ホストのカーネルがディスクをマウントする runtime class（gVisor）では使わせない（ノードと towa-api が `UNSUPPORTED` で断る）。テナントが細工した ext4 をホストのカーネルが読むと、ファイルシステムの実装の欠陥がホストへの攻撃の入口になるためである。gVisor のマシンから commit した Image は、ゲストの書き込みがホストのカーネルを通っているので印を付けず、どちらの class でも使える。runtime class は、ゲストがブロックを書くことを capability `disk.guest_blocks` で申告する。
- **ディスクを Image より大きくするとき**：Firecracker では、ホストの `e2fsck` と `resize2fs` をやめ、towa-guest-agent が起動のときに、ゲストのカーネルでルートの ext4 をオンラインで広げる（`EXT4_IOC_RESIZE_FS`）。ホストの道具（ユーザー空間で動くが、ファイルシステムを解釈する）にも、ゲストが書いたファイルシステムを読ませないためである。gVisor は、印のない Image だけを使うので、ホストで広げたままにする。
- **マシンに固有の状態**：towa-guest-agent は、前回このディスクで動いたマシンの ID を `/var/lib/towa/machine-id` に記録する。towa-node が `Hello` で渡すマシンの ID と違えば、`/etc/machine-id`（と `/var/lib/dbus/machine-id`）を新しい値にし、SSH のホスト鍵を消して `ssh-keygen -A` で作り直し（Image に `ssh-keygen` があるとき）、systemd の乱数の種を消し、前のマシンの egress の CA を信頼ストアから外してから、ID を記録する。空の `/etc/machine-id` は、systemd が起動のときに作る印なので、そのままにする。kanata の CA は、まだ信頼ストアのファイルに書いている（上の決定の `/run` のバンドルは、まだ作っていない）ので、このときに外す。
- **タグ**：Image の名前（作るときに付け、付け替えない）とは別に、Project の中のタグ（`image_tags`）を置き、別の Image に付け替えられるようにした。Template は Image の代わりにタグを指すことができ、そのときはマシンを作るたびに、その時点でタグが指す Image を使う。commit は、Image ができあがったときにタグを付け替える（失敗した commit はタグを動かさない）。
- **出どころ**：commit で作った Image は、親の Image、元のマシンとその世代、作った Principal を記録する。

- 2026-12-09：gVisor の towa-guest-agent の置き場所とソケットのパスを、段階 1b の実装に合わせた。

2026-12-08、設計レビューの指摘を受けて次を直した。

- towa-guest-agent の渡し方を「読み込み専用の別のドライブから PID 1 として起動する」から、Firecracker では initramfs、gVisor では版ごとの不変のパスの bind mount に改めた。前者は、カーネルが root のデバイスからしか init を探さないので成り立たず、restore のときに版がすり替わる危険もあった。通信路を vsock と Unix ソケットに決めた。
- towa-guest-agent が起動のたびに用意するもの（CA のバンドルと環境変数、ファイルの形のプレースホルダー、restore のフック、ユーザー空間の乱数の共有）を足した。
- ビルドを、chloe のゲストのカーネルの設定を前提にした BuildKit の既定のネットワークに改め、`--network host` の回避をやめた。
- sandstorm の `node/images.rs` に、拡張属性の保持とレジストリの認証を足す必要があることを書いた。

2026-12-09、段階 1b の実装に合わせて、gVisor の towa-guest-agent の置き場所（設定の `base_dir` の下）とソケットのパス（`/run/towa/io/agent.sock`）を直した。
