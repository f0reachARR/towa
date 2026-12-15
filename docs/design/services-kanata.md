# kanata を通すサービス名（案 B）

この文書は案であり、まだ決めていない。
[Project の中のサービス名](services.md)（案 A）と同じ目的を、使う側のマシンの中ではなく kanata で受ける形で設計し、二つを比べる。

Service の資源、届く範囲と権限、towa-node の表（`PutServices`）、サービスのマシンの側の中継（`ConnectPort`）、マシンの状態との関係は、案 A と同じにする。
この文書では、違うところだけを書く。

## 形の概略

```
使う側のマシン（network: egress）
アプリ ── DNS: db.towa.internal → 198.18.x.y（kanata の fake-ip）
   │ TCP 198.18.x.y:5432
   ▼ nftables の横取り
kanata：名前が *.towa.internal → 規則を見ずに転送（運用者の設定の [[forward]]）
   │ Unix ソケット + PROXY protocol v2（クライアント、名前、ポート）
   ▼
towa-node：表で (使う側, 名前, ポート) を引く ──ConnectPort──▶ サービスのマシンの 127.0.0.1:5432
```

アプリは、egress のマシンがもともと使う kanata の DNS で `db.towa.internal` を引き、その fake-ip のアドレスにつなぐ。
kanata は `*.towa.internal` への接続を、ruleset を見ずに towa-node のソケットへ渡し、どのマシンからの接続かを添える。
つなぐかどうかを決めるのは towa-node の表だけで、そこから先は案 A と同じである。

## 今の kanata でできること、できないこと

2026-12-15 に、kanata のブランチ `towa-1e` の文書と実装で次を確かめた。

- **できる**：
  - fake-ip の DNS は、どの名前の問い合わせにも、予約した範囲のアドレスで答え、上流の DNS には問い合わせない。towa の e2e の kanata も `dns.mode = "fake-ip"` で動かしている。
  - 横取りは、ポートに関係なくすべての TCP を kanata に向ける（towa の構成は `interception = "redirect"`）。kanata は、80 と 443 以外のポートの接続も、fake-ip の名前とポートで、何も読む前に判定する。
  - 運用者の設定の `[[forward]]` は、内部の名前（例：`ask.chloe.internal`）への要求を、ruleset を見ずに `unix:PATH` か `http://` の宛先に転送し、クライアントの名前をヘッダー `x-proxy-client` で渡す（クライアントが送った同じヘッダーは消す）。
- **できない**：
  - `[[forward]]` は HTTP の要求だけを扱い、`Host` の名前と完全に一致するものだけを転送する。任意のポートの TCP を、fake-ip の名前の接尾辞で転送することはできない。80 と 443 以外のポートの接続は、HTTP を読む部分に届く前に断られる。
  - PROXY protocol は、読むことも書くこともできない（`listen.proxy_protocol_from` は、設定すると「まだ対応していない」で起動を止める）。

## kanata への要望

towa は回避策を作らず、kanata 側で次を実装してもらう前提とする（[kanata への要望](kanata-requests.md)の方針）。
`kanata-requests.md` には、方針が決まってから載せる。

| 要望 | 形の案 |
| --- | --- |
| TCP の転送 | `[[forward]]` に、名前の接尾辞（`*.towa.internal`）と、任意のポートの TCP をそのまま渡す形を足す（例：`host = "*.towa.internal"`、`tcp = true`）。fake-ip の名前で、ruleset より先に、何も読む前に決める。HTTP の転送と同じく、期限の切れていない既知のクライアントの接続だけを転送する（渡す身元がないため） |
| クライアントの身元を渡す | 転送先につないだら、最初に PROXY protocol v2 の見出しを一つ書く。元の送信元と宛先のアドレスに加え、TLV で名前（標準の `PP2_TYPE_AUTHORITY`）とクライアントの名前を載せる |
| 記録 | 接続の記録に、転送したこと（HTTP の転送と同じ `Internal` の判定）と転送先を残す |
| 設定の確認 | 管理の API で、効いている `[[forward]]` を読めるようにする。towa-node が起動のときに、自分のソケットへの転送があることを確かめるため |

kanata の側で作るものは五つある（接尾辞での照合、ruleset の判定より前の TCP の経路、PROXY protocol v2 の書き出し、新しい種類の接続の記録、転送の設定を読む管理の API）。
すでにある `[[forward]]` と同じ考え方（運用者の設定で、ruleset を見ずに転送し、身元を添える）だが、実装の量は小さくない。

`[[forward]]` は運用者が kanata の設定ファイルに一度書くもので、towa-api が配る ruleset には何も足さない。
そのため、towa-api が kanata の設定の全体を組み立てて確かめる経路（[egress](egress.md)）に変更はなく、ruleset の規則との重なりも起きない。

`upstream.connect_to` を使う形や、towa-node がホストのアドレスで待ち受けて `allow_private` で通す形は取らない。
どちらも、どのマシンからの接続かを towa-node が知る手段がなく、後者は ADR 2 で `private.own` を宣言した意図（kanata をノードの上の待ち受けにつながせない）に反する。

ruleset の `tunnel` の規則に接続先（`to`）を足し、towa-api が使う側のマシンごとに規則を作る形も考えた。
しかし、規則は towa-node の表と同じ結びつきから作るので、kanata の判定は towa の判定の写しにしかならない。
しかも、二つの経路（egress の設定の版と `PutServices`）で同じことを配ることになり、共有の一覧の変更のたびに egress の設定の全体を確かめ直す。
ruleset の `tunnel` の規則に知らない欄を足すと、その機能のない kanata は設定の全体を断り、ノードのすべてのマシンの egress の変更が止まる。

## towa の側

### towa-api

- 効く条件、マシンのトークンを断ること、`PutServices` は、案 A と同じである。egress の設定には何も足さない。
- 結びついていない名前や `forbidden` の結びつきへの接続は、kanata の転送のあと towa-node が閉じるだけで、`machine.egress_denied` にはならない。案 A と同じく、`MachineStatus` の結びつきの状態だけが手がかりになる。
- `towa.internal` の下の名前への接続を kanata が拒否したとき（`[[forward]]` のない kanata か、設定の書き忘れ）、`machine.egress_denied` の `grantable` を偽にし、期限つきの許可でその名前を書くことを断る。許可を出しても、本物の DNS でその名前を引くだけで、サービスにはつながらないためである。

### towa-node

- kanata のためのソケットで待ち受け、PROXY protocol v2 の見出しを一つだけ読んで、クライアント（使う側のマシン）、名前、ポートを得る。見出しが二つ以上、または欠けていれば、接続を閉じる。
- ソケットは 0660 で作り、グループを kanata のグループにする（`connect` にはソケットのファイルへの書き込みの権限が要るため）。そのうえで、つないできたプロセスの uid を `SO_PEERCRED` で確かめ、設定した kanata の uid か root でなければ閉じる。同じグループのほかのプロセスに見出しを偽らせないためである。
- 表で (使う側, 名前, ポート) を引き、サービスのマシンに `ConnectPort` を開く。表にない組は閉じる。
- 起動のとき、kanata の管理の API で `*.towa.internal` が自分のソケットに転送されることを確かめ、確かめられたときだけ capability `machine.services` を申告する（capability `egress` を kanata の機能で決めているのと同じ）。kanata が古い版でも、egress のほかの働きには影響しない。
- kanata は別のサービスで、再起動すると設定が変わりうる。towa-node は kanata の再起動に気付いたとき（世代が変わり、設定の適用が 412 になったとき）にも確かめ直す。転送がなくなっていれば、capability は `Hello` で一度申告したものなので取り下げず、`NodeStatus` にサービスの誤りを載せ、towa-api は使う側の結びつきを `unsupported` にする。
- パスは、kanata が管理の API で返すものと比べる。kanata が別のマウントの名前空間（systemd の `PrivateTmp` など）で動くと、同じソケットでも見えるパスが違うことがあるので、その構成では運用者がパスを合わせる。
- 案 A と違い、`machine.services` は kanata の設定に左右される。転送のないノードには、使う側だけでなくサービスのマシンも置けない。ノードが一つのあいだは問題にならない。
- 上限は、ソケットで受けた接続を、見出しのクライアントごとに数える。kanata には、クライアントごとの接続の上限がない。

### towa-guest-agent

使う側のマシンには、新しい機能を足さない。
ただし、egress のマシンとして動くための今の条件（capability `egress`、`resolv.conf` をゲートウェイに向けること、CA の配置）は要る。
サービスのマシンの側は、案 A と同じく `port.connect` があれば足りる。

## 外に出したくないマシン

案 B では、使う側が egress のマシンでなければならない。
サービスのほかに何も許さない profile（規則のない ruleset）にすれば、外には出られない。
`enforce` では、当てはまる規則のない 80 と 443 以外の接続は `not-allowed` で断られ、80 と 443 は HTTP として読まれて断られる。
fake-ip の DNS は上流に問い合わせないので、DNS で外にデータを出すこともできない。

ただし、`none` のマシンと同じではない。

- **動いているあいだに広がる**：`none` のマシンは、止めない限りネットワークを持てない。egress のマシンは、動いているあいだも、`machines:write` を持つ人の追加の ruleset、Project の admin の期限つきの許可、運用者の profile の変更で、外に出られるようになる。
- **monitor モード**：kanata の monitor モードは、80 と 443 の HTTP の判定だけを緩め、ほかのポートの判定は変えない。サービスだけを許すつもりの profile を monitor にすると、HTTP と HTTPS は外に出る。この用途の profile は `enforce` にする。
- **今の `none` のマシン**：`network` は止まっているあいだにしか変えられない。今ある `none` のマシンを使う側にするには、一度止める。

## 案 A との違い

| 項目 | 案 A（towa-guest-agent が待ち受ける） | 案 B（kanata の `[[forward]]` を通す） |
| --- | --- | --- |
| 使う側のネットワーク | `none` でも使える | `egress` が要る。外に出したくなければ、何も許さない profile（`enforce`）にする。ただし動いているあいだに広げられる |
| つなぐかを決めるもの | towa-node の表 | towa-node の表（kanata は判定せず転送する） |
| ADR 6 の「egress の外に穴を開ける」 | 経路は kanata の横取りの外にあり、kanata のログに載らない | 経路は kanata の横取りの中にあり、kanata のログに接続の記録が残る（運用者が読む。towa のイベントにはならないので、towa から見える範囲は案 A と同じ）。サービスのマシンを通した間接の egress は、どちらでも残る |
| 名前の引き方 | `/etc/hosts`（`nsswitch.conf` と、`/etc/hosts` を引かないアプリに左右される） | DNS（egress のマシンがもともと使う経路） |
| 使う側のマシンの中の変更 | 待ち受け、`/etc/hosts`、新しいゲストの RPC が二つ、capability `services` | なし（egress のマシンとして動く今の条件だけ） |
| gVisor で確かめること | `127.0.0.1` 以外のループバックでの待ち受けと、それを持ったままの checkpoint | なし（egress の経路は段階 1e で両方のクラスで通っている） |
| ポートの重なり | マシンの中のサーバーとぶつかりうる（`bind_failed`） | 起きない（fake-ip のアドレスは名前ごとに別） |
| 効かなくなったときの切断 | towa-node が切る | 同じ（kanata は判定しないので切らない） |
| 古い版 | 古い towa-guest-agent では `unsupported` | kanata に機能がなければ、towa-node が `machine.services` を申告しない。egress の設定は断られない |
| 外の部品への依存 | なし | kanata に機能を足すまで作れない |
| フォーク（段階 3） | 待ち受けとアドレスを写す | 子は新しい kanata のクライアントなので、受け継いだ fake-ip のアドレスは、段階 3 の fake-ip の書き出しと取り込みができるまで `direct-ip` で断られる（egress の接続と同じ） |
| 中継の段数 | アプリ → エージェント → vsock → towa-node → サービス | アプリ → kanata → Unix ソケット → towa-node → サービス |

## 推す案

案 B を推す。

- 使う側のマシンの中に何も足さないので、案 A で確かめていない点（gVisor のループバック、`/etc/hosts` の引かれ方）と、ポートの重なりがなくなる。
- 経路が kanata の横取りの中に入り、接続が kanata のログに残る（towa のイベントは案 A と同じ）。ADR 6 が経路を開かないとした理由の二つ目（kanata の egress の外に穴を開ける）のうち、見えないという点には答えられる。サービスのマシンを通した間接の egress は、案 A と同じく残り、権限で狭める。
- kanata への要望は、運用者の設定の `[[forward]]` と同じ考え方を TCP に広げるもので、towa-api の egress の組み立てには触れない。kanata の側で作るものは五つあり、小さくはない。

失うのは、`none` のマシンから使えることである。
外に出したくないマシンには何も許さない profile の egress のマシンを使えるが、動いているあいだに広げられる点で `none` より弱い。
この差が問題になる使い方（外に出られないことを保証したいテスト）が多ければ、案 A を選ぶ理由になる。

kanata に機能を足すまで、案 B は作れない。
kanata の変更は kanata のリポジトリで行い、towa の作業からは触らない。

## 確かめていないこと

- 何も許さない profile の egress のマシンから外に出られないことを、e2e で確かめていない（実装を読んで判断した）。
- PROXY protocol v2 の見出しの TLV の種類（クライアントの名前に使う番号）は、kanata と決める。
