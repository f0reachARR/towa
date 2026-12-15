# kanata を通すサービス名（案 B）

この文書は案であり、まだ決めていない。
[Project の中のサービス名](services.md)（案 A）と同じ目的を、使う側のマシンの中ではなく kanata で受ける形で設計し、二つを比べる。

Service の資源、届く範囲と権限、サービスのマシンの側の中継（`ConnectPort`）、マシンの状態との関係、上限は、案 A と同じにする。
この文書では、違うところだけを書く。

## 形の概略

```
使う側のマシン（network: egress）
アプリ ── DNS: db.towa.internal → 198.18.x.y（kanata の fake-ip）
   │ TCP 198.18.x.y:5432
   ▼ nftables の横取り
kanata：クライアント = 使う側のマシンの ID、名前 = db.towa.internal、ポート = 5432
   │ tunnel の relay の規則（towa-api が使う側のマシンごとに作る）
   │ Unix ソケット + PROXY protocol v2（クライアント、名前、ポート）
   ▼
towa-node：表で (使う側, 名前, ポート) を引く ──ConnectPort──▶ サービスのマシンの 127.0.0.1:5432
```

使う側のマシンの中には何も足さない。
アプリは、egress のマシンがもともと使う kanata の DNS で `db.towa.internal` を引き、その fake-ip のアドレスにつなぐ。
kanata はその接続をクライアント（マシン）と名前とポートで判定し、towa-node の Unix ソケットに渡す。
towa-node から先は案 A と同じである。

## 今の kanata でできること、できないこと

2026-12-15 に、kanata のブランチ `towa-1e` の文書と実装で次を確かめた。

- **できる**：
  - fake-ip の DNS は、どの名前の問い合わせにも、予約した範囲のアドレスで答える。`db.towa.internal` にもアドレスが返る。towa の e2e の kanata も `dns.mode = "fake-ip"` で動かしている。
  - 横取りは、ポートに関係なくすべての TCP を kanata に向ける。`tunnel` の規則は、80 と 443 以外のポートでも、名前とポートで接続を判定できる。
  - 接続は、towa-node が付けたクライアントの名前（マシンの ID）で見分けられる。
  - `tunnel` と `passthrough` の接続は、設定を当て直すたびに新しい設定で判定し直され、許されなくなった接続は閉じられる。
  - PROXY protocol v2 を読む実装はある（信頼する L4 のロードバランサーからの受け付け用）。
- **できない**：`tunnel` は、名前を DNS で引いた本物の宛先につなぐだけである。接続先を差し替える仕組みは、HTTP の `route` と、開発と試験用の全体の設定 `upstream.connect_to` しかない。towa-node に渡すには、kanata に機能を足す必要がある。

## kanata への要望

towa は回避策を作らず、kanata 側で次を実装してもらう前提とする（[kanata への要望](kanata-requests.md)の方針）。
`kanata-requests.md` には、方針が決まってから載せる。

| 要望 | 形の案 |
| --- | --- |
| tunnel の接続先の指定 | `tunnel` の relay の規則に `to = "unix:PATH"` を足す。名前を DNS で引かず、そのソケットにつなぐ |
| 接続先として許すソケット | 運用者の設定（例えば `relay.sockets`）に並べたパスだけを `to` に書ける。ruleset を書ける人が、ホストの任意のソケットにつながせないためである（`secrets.file_refs` と同じ考え方） |
| クライアントの身元を渡す | ソケットにつないだら、最初に PROXY protocol v2 の見出しを書く。元の送信元と宛先のアドレスに加え、TLV で名前（標準の `PP2_TYPE_AUTHORITY`）、クライアントの名前、決めた規則の ID を載せる |
| 記録 | 接続の記録に、渡したソケットを残す |

`upstream.connect_to` を使う形や、towa-node がホストのアドレスで待ち受けて `allow_private` で通す形は取らない。
どちらも、どのマシンからの接続かを towa-node が知る手段がなく、後者は ADR 2 で `private.own` を宣言した意図（kanata をノードの上の待ち受けにつながせない）に反する。

## towa の側

### towa-api

- 使う側のマシンごとに、効いている結びつきだけを `tunnel` の規則にした ruleset（`hosts = ["db.towa.internal"]`、`ports = [5432]`、`to` は towa-node のソケット）を作り、そのマシンの kanata のクライアントに足す。期限つきの許可（allow だけの ruleset）をマシンごとに足すのと同じ組み立ての経路に載せる。
- `towa.internal` とその下の名前は予約し、運用者の ruleset と期限つきの許可で書くことを断る。kanata の relay の規則は、同じホストのほかの規則と重なってはならないので、ほかの規則が重なると relay の規則ごと効かなくなるためである。予約した名前の拒否は、`grantable` を偽にする（許可では直らない）。
- 効く条件と、マシンのトークンを断ることは、案 A と同じである。

### towa-node

- kanata のためのソケット（0600）で待ち受け、PROXY protocol v2 の見出しから、クライアント（使う側のマシン）、名前、ポートを読む。ソケットには kanata と root しかつなげないので、見出しを信じてよい。
- 表（案 A と同じ `PutServices`。`blobs` に保存する）で (使う側, 名前, ポート) を引き、サービスのマシンに `ConnectPort` を開く。kanata の判定とは別に、表にない組は断る。
- 表を当て直したときに外れた結びつきの接続を切るのは、案 A と同じである。kanata も、設定を当て直したときに許されなくなった tunnel を閉じる。

### towa-guest-agent

使う側では何も変えない。
サービスのマシンの側は、案 A と同じく `port.connect` があれば足りる。

## 案 A との違い

| 項目 | 案 A（towa-guest-agent が待ち受ける） | 案 B（kanata を通す） |
| --- | --- | --- |
| 使う側のネットワーク | `none` でも使える | `egress` が要る。外に出したくないマシンには、サービスの規則のほかに何も許さない profile を使う |
| ADR 6 の「egress の外に穴を開ける」 | 穴が残る。通信は kanata の規則にも記録にも載らない | kanata の規則で判定し、接続の記録に残る。サービスのマシンを通した間接の egress は、どちらの案でも残る |
| 名前の引き方 | `/etc/hosts`（`nsswitch.conf` と、`/etc/hosts` を引かないアプリに左右される） | DNS（egress のマシンがもともと使う経路） |
| 使う側のマシンの中の変更 | 待ち受け、`/etc/hosts`、新しいゲストの RPC が二つ | なし。古い towa-guest-agent や init でない動かし方のイメージでも使える |
| gVisor で確かめること | `127.0.0.1` 以外のループバックでの待ち受けと、それを持ったままの checkpoint | なし（egress の経路は段階 1e で両方のクラスで通っている） |
| ポートの重なり | マシンの中のサーバーとぶつかりうる（`bind_failed`） | 起きない（fake-ip のアドレスは名前ごとに別） |
| 効かなくなったときの切断 | towa-node が切る | towa-node と kanata の両方が切る |
| 外の部品への依存 | なし | kanata に機能を足すまで作れない |
| フォーク（段階 3） | 待ち受けとアドレスを写す | kanata の fake-ip の書き出しと取り込みが要る（egress でもともと段階 3 に要るもの） |
| 中継の段数 | アプリ → エージェント → vsock → towa-node → サービス | アプリ → kanata → Unix ソケット → towa-node → サービス |

## 推す案

案 B を推す。

- ADR 6 が経路を開かないとした理由の二つ目（kanata の egress の外に穴を開ける）に、案 B は答えられる。サービスへの接続も kanata の規則で判定され、記録に残り、設定を変えれば閉じられる。案 A は、穴があることを認めて権限で狭めるだけである。
- 使う側のマシンの中に何も足さないので、案 A で確かめていない点（gVisor のループバック、`/etc/hosts` の引かれ方）と、ポートの重なりがなくなる。
- 失うのは、`none` のマシンから使えることである。外に出したくないマシンは、サービスの規則のほかに何も許さない profile の egress のマシンにすれば、同じ目的を果たせる。違いは、ネットワークの装置と kanata のクライアントを一つ使うことだけである。

ただし、kanata に機能を足すまで、案 B は作れない。
kanata の変更は kanata のリポジトリで行い、towa の作業からは触らない。

## 確かめていないこと

- kanata の monitor モードの profile で、`tunnel` の規則がどう扱われるか。
- サービスの規則だけを許す profile で、マシンの中から外に出られないこと（ほかの規則がないときの既定が拒否であること）を、e2e で確かめていない。
- kanata のクライアントごとの接続の上限があるか。DB の接続プールが届くかどうか。
