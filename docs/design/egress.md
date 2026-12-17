# egress（段階 1e）

段階 1e では、マシンの外への通信を kanata に通し、egress の設定を towa が正を持って配る（[計画](../plan.md#1eegress)）。
完了条件は次の三つである。

- 許していない宛先が遮断され、拒否がイベントとして読めること。
- プレースホルダーが本物の値に置き換わり、本物の値がゲストに入らないこと。
- Credential を取り消すと、次の調停で置き換えが止まること。

身元と配布の考え方は [ADR 2](../adr/0002-egress-identity.md)、誰のために動くかは [ADR 5](../adr/0005-principal-egress.md)、設定の合成の約束は [egress の設定がマシンにどう効くか](egress-config.md) で決めてある。
この文書は、それを段階 1e でどう作るかを決める。

## 段階 1e で作らないもの

- フォークでの fake-ip の移しかえ。計画の 1e の項目に入っているが、フォークは段階 3 で作り、kanata の fake-ip の書き出しと取り込みも段階 3 で要る（[kanata への要望](kanata-requests.md)）。
- broker（段階 2）。段階 1 の Credential は、secret source を参照するものだけを扱う。
- `towa egress diff` と `towa egress apply`、`POST /machines/{id}/egress:evaluate`。完了条件の e2e が二つのランタイムで通ってから、同じ段階の後半で足す。Project が選べる profile と ruleset の絞り込み（`allowed_profiles` と `allowed_rulesets`）は、2026-12-17 に足した。

## kanata 側の変更

2026-12-10 に、kanata のリポジトリで次を実装した（ブランチ `towa-1e`）。

| 要望 | kanata での形 |
| --- | --- |
| カーソルつきで永続化した拒否のイベント | `GET /v1/denials?after=&limit=&wait=`。拒否の記録をストアに連番つきで書き、番号は再起動をまたいで使い回さない。ストアを作り直すと `store` の ID が変わる。上限（`log.denials`、クライアントごとの `log.denials_per_client`）を超えた古いものは消え、`oldest` で分かる。書けなかった記録は、件数を持つ `dropped` の記録が代わりに入る |
| 自分のアドレスの範囲の宣言 | 設定の `private.own`。範囲のアドレスを kanata 自身のアドレスと同じく特別な宛先として扱う |
| inject rule と rewrite rule の重なりの警告 | 検証の警告 `inject-overlap`（同じヘッダーかパラメーターに書く二つの inject rule）と `rewrite-overlap`（一部が重なる同じ種類の rewrite rule） |
| 同じ secret を別のヘッダーに書く変更の報告 | `reach_growth` の宛先に、書く場所（`target`。`header authorization` など）を足した。同じホストの別のヘッダーへの書き込みも増加として出る |

## ノードの構成

```
ゲスト ──(固定のアドレス)── netns（SNAT で 10.77.<n>.2 に）── veth ── ホスト
                                                                      │ nftables：横取りして kanata へ
                                                                      ▼
                                                                    kanata ──▶ 外
towa-node ──admin.sock──▶ kanata（PUT /v1/config、GET /v1/denials）
```

### マシンのネットワーク

- Template（と Machine）に `network` を持たせる。`none`（既定）は段階 1a からのとおり、空の netns でネットワークの装置を持たない。`egress` のマシンだけが、次の装置と kanata のクライアントを持つ。段階 1a から 1d の試験と保証は、`none` のマシンで変わらない。
- アドレスは、ノードの範囲（`10.77.0.0/16`）を /30 に割った番号 n で表す。ホスト側が `10.77.<n>.1`、kanata に見せる送信元が `10.77.<n>.2` である（ADR 2）。番号は towa-node が割り当てて状態に持ち、マシンの削除で kanata のクライアントを消したあとに返す。
- ゲストのアドレスは、すべてのマシンで同じ固定のもの（`172.31.255.2/24`、ゲートウェイは `.1`）にする。netns の中で `10.77.<n>.2` に SNAT する。ゲストの設定がマシンごとに変わらないので、suspend と復元（段階 1f）、フォーク（段階 3）でゲストの中を書き換えずに済む。
- Firecracker：マシンの netns に tap を置く。gVisor：runsc はネットワークの装置のアドレスを自分のネットワークスタックに移すので、マシンの netns の内側に入れ子の netns を作り、そこに veth の片端を置く（段階 0 の項目 6 と同じ形）。
- ホスト側の veth の名前は `<接頭辞><n の 16 進>` にする。接頭辞は設定で決め、名前が 15 文字を超えないように短く（既定は `tw`）する。試験は別の接頭辞を使い、同じホストのほかの towa-node とぶつからないようにする。
- 段階 1a と 1b の検査（netns が空であること、ループバックしかないこと）は消さずに、「決めた装置だけがあること」に改める。

### 横取りと遮断

kanata は自分ではファイアウォールを変えない（kanata の `docs/deployment.md`）。
towa-node が、起動のときにノードの nftables のテーブルを入れる。

- kanata の `nft-rules --interface '<接頭辞>*'` が出力する規則（クライアントの通信をすべて kanata に向け、ほかを落とす）。
- towa 自身の規則：マシンのインターフェースから来た通信の転送は、すべて落とす。kanata の横取りは転送ではなく受信になるので、横取りの規則が欠けていても、通信は外に出ずに落ちる（閉じる側に倒れる）。
- Docker が同居するノードでも、`DOCKER-USER` には規則を入れない。ADR 2 では入れるとしていたが、横取りした通信は kanata の待ち受けで終わり、転送されないので、Docker の FORWARD の方針は効かない（Docker が動いている sagit の試験で確かめた）。

横取りが効いていなくても、kanata は気付けない（段階 0 の項目 6 で、ワイルドカードの書き間違いが実際に起きた）。
そこで、towa-node は二か所で確かめる。

- ホスト側：egress のマシンを起動する前に、自分のテーブルと横取りの規則が入っていることを確かめる。
- ゲスト側：ゲストから `proxy.internal` の `whoami` を引き、自分のクライアント（マシンの ID）が返ることを確かめる。返らなければ running にしない。

ゲスト側の確かめは、towa-node を再起動したあとにも、動いているマシンごとに一度やり直す（確かめたことはメモリにだけ持つため）。
このときの失敗の扱いは、起動の直後と分ける（2026-12-17 に決定）。

- 起動（restore を含む）の直後に確かめられなければ、理由を問わずマシンを止める（restore では suspend し直す）。
- 再起動のあとに見つけた動いているマシン（towa-node の起動のときに running だったもの。running でなくなるまで）は、kanata がそのマシンの通信を自分のものとして扱っていない証拠があるときだけ止める。同じ towa-node のうちに起動したマシン（確かめや停止に失敗して動き続けたものを含む）は、起動の直後と同じく、理由を問わず止める。証拠とは、アドレスがない、`whoami` が別のクライアントを返す、ゲストが capability `egress` を申告しない、のどれかである。
- ゲストに問い合わせられない、またはゲストが `whoami` を読めない（kanata が止まっているなど）ときは、止めずに寄せの間隔を空けて確かめ直す。`MachineStatus.error` と condition の `Retrying` で報告する。kanata が止まっているあいだの towa-node の再起動で、動いていたマシンをすべて止めないためである。そのあいだも、横取りされない通信はホストの規則で落ちる（閉じる側に倒れる）。
- 起動のあと確かめる前に towa-node が落ちたマシンも、再起動のあとは動いていたマシンとして扱う。確かめたかどうかを永続的な状態に持たないので、二つを区別できない。

### kanata の動かし方

kanata は、運用者が towa-node とは別のサービス（systemd など）として動かす（2026-12-10 に決定）。
towa-node の再起動で kanata とマシンの通信が巻き込まれないようにするためである。

- kanata の設定ファイル（待ち受け、`admin.socket`、`private.own`、`log.denials`）は運用者が書く。towa-node の設定には、kanata の `admin.sock` の場所と、kanata に宣言させる範囲（`10.77.0.0/16`）を書く。
- towa-node は起動のときに、kanata の `GET /v1/capabilities` で `denials`、`private.own`、`warnings.inject-overlap`、`reach.target` があることを確かめ、なければ egress のマシンを起動しない。kanata の設定ファイルの中身（`private.own` が範囲を含むか）は、kanata の API からは読めないので、運用の手順書で約束する。

## kanata の設定の組み立て

towa-api は、ノードごとに **egress の設定** を組み立てて、ノードのプロトコルで towa-node に渡す。

- 共有の部分：そのノードのマシンが参照する secret source、secret、ruleset、profile を、kanata の資源の JSON のまま。
- マシンごとの部分：マシンの ID ごとに、profile、追加の ruleset（期限つきの許可は期限の時刻つき）、slot の割り当て。
- 版：towa-api が上げる番号。towa-node は古い版を受け取っても捨てる。

送信元のアドレスはノードが割り当てるので、towa-api は持たない。
towa-node が、受け取った egress の設定と自分のマシンのアドレスから、kanata の設定の全体を作る。

- クライアントは、egress のマシンのうち、マシンごとの部分があるものだけにする。名前はマシンの ID、送信元は `10.77.<n>.2/32` である。
- 期限の過ぎた許可は、towa-node が外す。受け取った egress の設定は状態に持つので、towa-api が止まっていても、towa-node が期限の時刻に外して適用し直す。
- 適用は `PUT /v1/config` に、直前に適用した世代を `If-Match` で付けて行う。ノードの中で直列にする。kanata の再起動やストアの作り直しで世代が合わず 412 になったときは、kanata の今の世代を読み直してから全体を送り直す（kanata の設定を書くのは towa-node だけなので、上書きしてよい）。
- 適用のあとに `GET /v1/config` の世代を状態に持ち、towa-node の再起動のあとは、今の kanata の設定と自分の組み立てた設定が違えば適用し直す。
- towa-node は、次の許可の期限まで、ただし 60 秒より長くは待たずに、設定を組み立て直す（kanata の再起動に 1 分のうちに気付くため）。組み立てた設定が前に適用したものと同じで、kanata の世代（`GET /v1/config` の ETag）も前の適用のままなら、`PUT` しない（2026-12-17 に追加）。世代が変わっていれば、kanata が設定を失ったものとして送り直す。前に送った設定とそのときの世代は、適用が失敗しても覚えておく（拒否も途中の失敗も、kanata の世代で見分けられる）。towa-node の起動の直後は、必ず送る。
- **kanata が設定を拒んだとき**（2026-12-17 に追加）：towa-node は、kanata が最後に受け付けた egress の設定と、そのときのクライアントの組を覚えておく。最新の設定が拒まれたら、覚えた設定から、期限の過ぎた許可と、その後に消えたクライアント（アドレスを返したもの、アドレスが変わったもの、最新の設定にマシンごとの部分がないもの）を除いて組み立て、それを送る。残るクライアントは、最新の設定の同じマシンの部分と名前で積を取る。ruleset は最新の設定にも同じ名前があるものだけを残し、期限は二つのうち早いほうにする。secret は最新の設定にも同じ名前と同じ値であるものだけを残す。profile は受け付けた設定のままにする。最新の設定にしかない取り消し（Credential の secret を外すなど）も、拒否が続くあいだに効かせるためである。許可は allow だけなので、これは kanata が受け付けた設定を狭めるだけである。拒まれた最新の設定のままにすると、kanata は最後に受け付けた設定を持ち続け、期限の過ぎた許可が効いたままになり、マシンの削除も kanata がクライアントを外すまで終わらないためである。
  - 拒否は状態に残る（ノードの `egress.error`。`applied_version` は最後に受け付けた版のまま）。代わりの設定を kanata が受け付けると、覚えた組もそれに合わせて狭める。後で同じマシンが付き直しても、代わりの設定には戻さない。新しいマシンは、最新の設定が受け付けられるまで kanata のクライアントにならず、起動を待つ。
  - towa-node は 2 秒ごとに最新の設定を送り直す。代わりの設定は、kanata が今持つもの（前に送った設定で、kanata の世代がそのときのまま）と同じなら送らない。最新の設定が拒まれたら、同じ版の最新の設定は、クライアントの組が変わっても 2 秒のあいだ送らない。代わりの設定が拒まれたら、代わりの設定は 2 秒のあいだ送らない。マシンの付け外しが適用を何度起こしても、拒まれるものを送るのは、2 秒に最新と代わりの一つずつまでである（towa-api から新しい版が届いたときは、その版をすぐ送る）。代わりの設定も拒まれたら、両方の拒否を状態に書き、2 秒後にまた試す。
  - マシンの付け外しは、呼び出しの後に始まった適用の結果を待つ。呼び出しの前に始まった適用は、変わったクライアントの組を見ていないので、その誤りでは失敗にしない。
  - 覚えた設定はメモリにだけ持つ。towa-node が再起動すると、次に kanata が設定を受け付けるまで代わりはなく、拒否されれば kanata は今の設定を持ったままになる（状態に書く）。再起動の前から拒まれ続けていた場合にだけ起きることで、ストアに持つほどの場面ではないと判断した。
  - 試験は `crates/towa-node/tests/egress.rs`（kanata は偽物）。

### 検証

towa-api は、kanata の検証のライブラリ（`kanata-policy`）をそのまま使い、egress の資源の変更を受け付ける前に、組み立てた設定を検証する。

- 誤りは変更を拒否する。警告のうち、`inject-overlap`、`rewrite-overlap`、`rewrite-shadowed` は誤りとして扱う（[egress の設定がマシンにどう効くか](egress-config.md#順序が効く場面を作らない)）。
- `reach_growth` が空でない変更は、確認（要求に `confirm_reach_growth: true`）がなければ拒否し、増える宛先を返す。
- 検証するのは、全ノードをまとめた設定と、変更で設定が変わるノードの設定だけである。変わらないノードの設定は、前の変更のときに検証してある。組み立ては要求のタスクで行い、kanata のライブラリでの検証は、非同期の処理を止めないよう、ブロックしてよいスレッド（`spawn_blocking`）で行う。

ノードに問い合わせて kanata の `dry_run` を使う形にしなかったのは、ノードが止まっていると変更を受け付けられなくなるためである。
ライブラリは kanata と同じ版を使う（ノードの kanata と版がずれると、検証の結果がずれる）。

## マシンの起動と削除の順序

起動（ADR 2 の手順を、段階 1d までの制御ループに足す）：

1. アドレスの番号を割り当て、状態に書く。
2. netns とインターフェースを作る。
3. kanata にクライアントを入れた設定を適用する。egress の設定にこのマシンの部分がまだなければ、起動を待つ（再試行できる誤り）。
4. マシンを起動する。
5. towa-guest-agent に egress の準備を頼む（CA を信頼ストアに入れ、`whoami` を引き、プレースホルダーを読む）。
6. `whoami` がマシンの ID であることを確かめてから、running と報告する。

削除：マシンを止め、クライアントを外した設定を適用し、netns とインターフェースを消してから、番号を返す（ADR 2 の「解放はクライアントの削除より後」）。

## ゲスト

towa-guest-agent は capability `egress` を申告し、新しい RPC で egress の準備を受け持つ。
申告していないゲストの egress のマシンは、起動を失敗にする（古い towa-guest-agent は準備をせずに running になってしまうため）。

- kanata の CA（towa-node が kanata の `/ca.pem` から読んで渡す）を、ゲストの信頼ストアに入れる。Image に焼き込まない（ADR 4）。Debian 系と Alpine 系の置き場所に書き、束ねたファイルを作り直す。
- `resolv.conf` のネームサーバーをゲートウェイにする（kanata の横取りが DNS を受ける）。
- `GET http://proxy.internal/v1/placeholders` を読み、slot の `hints.env` の名前で、exec の環境変数に足す。towa-api はプレースホルダーを中継しない（ADR 2）。

## 拒否のイベント

towa-api の制御ループが、ノードごとに towa-node の新しい RPC で拒否を読む。
towa-node は kanata の `GET /v1/denials` をそのまま中継し、カーソルは持たない。
読むのは、ノードのセッションと同じ接続（gRPC の channel）で、セッションがノードを確かめた（`Hello` の `node_id` が記録と合った）後だけである。セッションが終わるか張り直されると、読んでいた分は捨て、次のセッションの接続で読み直す。

- カーソル（kanata の `store` と番号）は、towa-api が nodes の行に持ち、拒否のイベントを書くのと同じトランザクションで進める。読んだ記録は、イベントか件数のどちらかに必ず入り、二度は入らない。
- イベントは `machine.egress_denied`（Machine の Project に属する）。データは、kanata の記録のうち、宛先、ポート、method、path、理由、決めた規則である。接続の記録には method と path がなく、host もない場合がある（ADR 2）。
- kanata の `store` が変わったら、番号を 0 から読み直す。kanata の番号は付けた順に連続しているので、カーソルと最初の記録のあいだや、記録どうしのあいだの飛びは、kanata の上限で消えた件数である。それを `egress.denials_lost` のイベントにする。`dropped` の記録（kanata が書けなかった件数）も同じイベントにする。
- 名前がマシンの ID でない記録（クライアントでない通信）は、ノードのイベントにする。
- 一度に読んだ分のうち、同じ主体（マシンかノード）の拒否は 20 件までをイベントにし、残りは件数だけを `egress.denials_suppressed` にまとめる。拒否され続けるゲストが、kanata が拒否するのと同じ速さでイベントの表を大きくしないためである。どの記録が件数にまとめられるかは読む間合いで変わるので、すべての拒否を一件ずつ見たいときは、kanata の記録を見る。

### 承認の流れ（段階 2d）

towa は、承認の依頼を資源として持たない。
待つことと、誰にどう尋ねるかは上位層が持ち、towa は次の合図と、期限つきの許可の API を出す。

- **拒否**：`machine.egress_denied` のデータに `grantable` を載せる。kanata の理由が `not-allowed`（当てはまる allow がない）で宛先があるときだけ真で、許可（allow だけの ruleset）で通るようになる。deny の規則、内部のアドレス、知らないクライアントなどによる拒否は、許可では直らない。
- **まとめ方**：同じ主体（マシンかノード）の、同じ種類（要求か接続）、宛先、ポート、理由の拒否は、最初の一件から 1 分のあいだは件数だけを数え、`egress.denials_suppressed` にまとめる（`denial_marks` の表に、最後にイベントにした時刻を持つ）。再試行し続けるゲストがいても、初めて拒否された宛先はイベントになる。ただし、一度に読んだ分のうち、同じ主体の新しい拒否は 100 件までをイベントにし、それを超えた分は件数だけになる（多くの宛先を一度に試すゲストのため。もう一度拒否されれば、そのときイベントになる）。宛先のない接続の拒否（IP アドレスへの直接の接続など）は、ポートと理由ごとに一つにまとまる。同じ拒否が 1 分以内に繰り返されると、許可が切れた直後や、許可がポートを覆っていなかったときでも、新しいイベントにはならず件数だけになる。
- **効いたこと**：許可は、作った時点の egress の版を持つ。マシンのノードがその版以降を適用したと申告したら、`machine.egress_grant_applied` を一度だけ出し、許可の `applied` を真にする。再試行は、これを見てからにする。ノードが適用する前に期限が来た許可や、マシンが消えた許可には出さない。
- **期限切れ**：期限が来た許可について、制御ループが `machine.egress_grant_expired` を一度だけ出す。外すのはノードで、towa-api が動いていなくても期限どおりに外れる。このイベントは、そのことを知らせるだけである。
- **マシンごとのイベント**：`GET /v1/events?machine=<ID>` は、そのマシンのイベントだけを返す（`after` を省くと最新の `limit` 件）。マシンのトークンでは、自分と子孫に限る。
- **エージェントから**：towa-mcp の `egress_status` は、マシンの許可（`applied`、`expired`）と、最近の拒否と許可のイベントを返す。答えの `cursor` を `after` に渡すと、その後に起きたことだけを返す。TLS の接続の拒否では kanata の `hint` がゲストに届かないので、エージェントはこれで拒否を知る。
- **許可を与えられる者**：`egress:grant`（Project の admin）だけで、マシンのトークンでは与えられない。親への許可は子に引き継がれない。委任のトークンで許可すると、イベントには、権限の元として承認者が、持ち主として上位層のサービスが残る。
- **試験**：`crates/towa-api/tests/egress.rs`、`spawn.rs`、`mcp.rs` と、sagit の `scripts/e2e/2c.sh`（gVisor のマシンの中のエージェントが、拒否を見て、許可が効くのを待ち、再試行し、期限切れの後にふたたび拒否される）。

## API の資源

| 資源 | パス | 持つもの | 書く権限 |
| --- | --- | --- | --- |
| EgressSecretSource | `/v1/egress/secret-sources/{name}` | kanata の secret source の JSON | 運用者（`operator`） |
| EgressRuleset | `/v1/egress/rulesets/{name}` | kanata の ruleset の JSON | 運用者 |
| EgressProfile | `/v1/egress/profiles/{name}` | kanata の profile の JSON（slot の割り当ては持たない） | 運用者 |
| Credential | `/v1/credentials` | 持ち主の Principal、secret source と `ref`、使える `<ruleset>.<slot>`、Project で共有するか | `ref` で登録するのは運用者、値を送って登録するのは持ち主（`credentials:write`、段階 2a）。取り消しは持ち主（`credentials:write`）か運用者。読むのは運用者、持ち主、共有した Project を読める人（`machines:read`）で、持ち主のトークンは `credentials:read`（`credentials:write` はこれを含む）を持ち、共有した Project に届くものに限る。一覧は、見えるものだけを DB で選ぶ。説明は 500 バイトまで、取り消していない Credential は持ち主ごとに 100 まで（マシンのトークンのものは数えない。超えると `409`） |
| Machine の egress の欄 | `/v1/machines/{id}/egress` | profile、追加の ruleset、slot ごとの Credential | `machines:write`。Project が許す範囲の外の profile と ruleset を選ぶには `egress:grant` も要る（下の「Project が許す profile と ruleset」） |
| 期限つきの許可 | `/v1/machines/{id}/egress/grants`、`/v1/grants/{id}` | allow だけの ruleset（宛先とポート）と期限（省くとマシンの削除まで。運用者が上限を決めたときは、期限が要り、上限より先にはできない） | `egress:grant`（Project の admin） |

- 運用者の資源は、名前ごとに全体を書く（PUT）。CLI の `towa egress put` は、手元の JSON か TOML のファイルを送る。
- Credential の登録を運用者に限ったのは、段階 1 では `ref` が kanata の読める値を直接指すためである。持ち主が自分で書けると、他人の `ref` を指す Credential を作り、その値を許された宛先へ自分のマシンから送れてしまう。broker（段階 2）では、towa-broker が値そのものを持つようにし、利用者が自分の値（API で送る値や、OAuth で得たトークン）を自分の Credential として登録できるようにする（2026-12-10 に決めた）。利用者が送れるのは自分の値だけで、他人の値を指す `ref` がなくなるためである。段階 2a で作った（[towa-broker](#towa-broker段階-2a)）。
- Project は既定の profile を一つ持てる（`PATCH /v1/projects/{id}` の `default_profile`）。マシンの作成で profile を省くと、その名前をマシンの欄に書く（後から既定が変わっても追従しない）。
- **Project が許す profile と ruleset**（2026-12-17 に決めた。レビューの S47）：Project は、メンバーが選んでよい profile と ruleset の一覧を持つ（`PATCH /v1/projects/{id}` の `allowed_profiles` と `allowed_rulesets`）。
  - マシンの作成と egress の欄の変更で、`egress:grant` を持たない呼び出し元が選べるのは、Project の既定の profile、`allowed_profiles` の profile、`allowed_rulesets` の ruleset だけである。それ以外を選ぶと `403` で断る。`egress:grant` を持つ Project の admin は、運用者の用意したものを何でも選べる。
  - 変更の前からマシンの欄にある profile と ruleset は、一覧になくても残せる。admin が選んだ profile のマシンで、メンバーが Credential の割り当てだけを変えられるようにするためである。
  - マシンのトークンが作る子は、この判定をしない。子の欄は、親の profile と親の ruleset の一部に限られる（[ADR 6](../adr/0006-machine-authority-and-broker.md)）。
  - 一覧と既定の profile を変えられるのは、Project の `projects:admin`（Project の admin と運用者）で、トークンが `egress:grant` も持つときに限る。admin は `egress:grant` で何でも選べるので、一覧を変えられても、admin ができることは広がらない。`egress:grant` を外したトークンが一覧に足せると、足したものをそのまま選べて、外した意味がなくなる。既定の profile も、メンバーが `egress:grant` なしで選べるので同じである（2026-12-17、レビューで直した）。`egress:grant` のないトークンは、既定の profile を今と同じ値（ないときは `null`）でだけ送れる。違う値は、`null` で外すときも `403` で断る。
  - 変えると、`project.changed` のイベントに、変えた後の既定の profile と二つの一覧を載せる。
  - 一覧は、名前ごとに全体を置き換える。`null` か空の一覧で空にする。本文に書かなかった欄は変わらない。名前は、ある profile と ruleset に限る。一覧が名前を挙げている profile と ruleset は消せない（`409`）。
  - これまで、メンバーは `machines:write` だけでどの profile も ruleset も選べた。一覧は空から始まるので、移行のあとは、既定の profile 以外を選ぶのに `egress:grant` か一覧への追加が要る。
- Template と Machine の `network` は `none`（既定）か `egress` である。`egress` は、ノードが kanata を持ち、runtime class が `egress.managed` を申告しているときだけ選べる。
- Credential の結びつけの検査は ADR 5 のとおりである（egress の Principal 自身のものか Project の共有のもの、Credential の slot と結びつける slot が同じこと、ruleset がマシンに入っていること、slot ごとに一つ）。
- 組み立ての時点でも、Credential が使えるかを確かめ直す。取り消された Credential、無効になった持ち主の Credential、持ち主が Project を抜けた個人の Credential は、マシンの欄に残っていても配らない。
- Credential を取り消すと、使っているマシンの欄から割り当てを外し、egress の版を上げ、`credential.revoked` と、マシンごとの `machine.egress_changed` のイベントを出す。
- egress の設定を変える書き込み（運用者の資源、Credential の取り消し、マシンの欄、許可、egress のマシンの作成と忘却、Project の所属の変更）は、トランザクションの最初で egress の版を一つ上げる。制御ループは、版を読んでから行を読み、ノードの申告した版が古ければ組み立て直して送る。組み立ての元（`World`）は、版ごとに一つだけ読んでプロセスに覚えておき、ノードごとの制御ループ、外の broker への API の `List`、検証が使い回す。版が動けば読み直すので、DB を共有するほかの towa-api の書き込みも見落とさない。許可の期限が来ても版は上がらないので、覚えた `World` の許可のうち最も早い期限が来たら、読み直す。この使い回しは、組み立ての結果を変えうる書き込みがすべて版を上げることに頼る（ノードに設定を送り直すのも、同じことに頼っている）。書き込みのトランザクションでの検証は、覚えたものを使わず、トランザクションの中で読む。検証は、まだ何も指していない Credential の有無など、組み立ての結果を変えない行も見るので、版を上げない書き込みがあると、覚えたものでは誤るためである。ノードの `egress`（`version`、`applied_version`、`error`）と、towa-api の版（`latest_version`）は `GET /v1/nodes/{id}` で読める。

## towa-broker（段階 2a）

[ADR 6](../adr/0006-machine-authority-and-broker.md) の towa-broker は、kanata の broker v2 の `Resolve` に答える別のプロセス（`towa-broker CONFIG.toml`）である。

- **登録**：持ち主は `POST /v1/credentials` に `slot` と値を送る。slot が placeholder を一つ持つなら `value`（文字列）、`fields` を持つなら、その名前をすべて持つ `fields` にする。`source` と `ref` は送らない。towa-api は、towa-broker の secret source を `source` に、Credential の ID を `ref` に書く。値は合わせて 64 KiB までで、応答にもイベントにも出さない。CLI は `towa credential store --slot S [--value-file F | --field NAME=FILE ...]` で、値をコマンドラインに置かない（ファイルか標準入力から読む）。
- **登録できる人**：値の持ち主は、送った本人である。他人を持ち主にできるのは運用者だけで、Project で共有するには、その Project の admin（`projects:admin`）が要る。運用者が `ref` で登録するときに、towa-broker の secret source は使えない。
- **保管**：値は `credential_values` の表に、共通鍵（ChaCha20-Poly1305）で封をして置く。封には鍵の ID と、関連データとして Credential の ID を含めるので、別の行に移しても開かない。鍵は `towa-api credential-keygen` で作り（16 進の 32 バイト、0600）、towa-api と towa-broker の設定の `[broker]` の `key_files` に並べる。先頭の鍵で封をし、どの鍵でも開くので、新しい鍵を先頭に足せば替えられる。取り消すと、値の行を消す。
- **答え**：`Resolve` の `ref` を Credential の ID、`client` をマシンの ID として、Credential が towa-broker のものであること、マシンの欄のその slot に今結びついていること、組み立てと同じ条件で使えること（取り消されていない、持ち主が無効でない、個人のものなら持ち主が Project にいる）を毎回確かめる。満たさなければ値を返さず、理由（`reason`）だけを返す。返すのは、slot の inject rule が書く field だけである（kanata の broker の約束。交換のために持つ refresh token を kanata のキャッシュに置かない）。値には設定の `ttl_secs`（既定 60 秒）の `ttl` を付ける。ログインで得た値（段階 2g）には、アクセストークンの期限を `expires_at` として付け、`ttl` を期限までに縮め、期限を過ぎると理由 `login-expired` で返さない。
- **待ち受け**：同じホストの kanata には Unix ソケット（`listen = "unix:PATH"`。ソケットは 0600）、ほかのホストからは mTLS（`listen = "tcp:HOST:PORT"` と `[tls]` の `cert`、`key`、`client_ca`）で待ち受ける。答えは値そのものなので、クライアント証明書なしの TCP では待ち受けない。ソケットは最初から 0600 で作るので、kanata は towa-broker と同じ uid（か root）で動かす。動いている towa-broker のソケットは奪わない。
- **冪等キー**：送り直しを見分けるための要求のハッシュには、値をそのまま入れず、鍵から導いた HMAC に置き換えて入れる。DB を読めても、鍵がなければ値の候補を試せない。
- **DB**：towa-api と同じ DB を読み、スキーマは変えない。towa-api より古いスキーマの DB では起動しない。
- kanata への定義は、運用者が towa-broker を指す `grpc` の secret source を登録し、その名前を towa-api と towa-broker の `[broker]` の `source` に書く。

### 段階 2a で作っていないもの

- API で送った値の差し替え。今は取り消して作り直す。ログインで得た値は、ログインし直しと更新で差し替わる（段階 2g、[マシンの外でのログイン](logins.md)）。
- 運用者が ruleset の slot の `fields` を後から変えたときの確かめ。持っている値の field の名前は古いままになり、kanata は値を得られない。
- kanata の broker rule（`broker`）に渡す slot の値。今の towa-broker は inject rule の field だけを返す。
- towa-broker が、問い合わせてきた kanata のノードと、マシンのノードが同じかを確かめること。ノードごとのクライアント証明書から、ノードを引けるようにしてから足す（段階 4 の mTLS と合わせる）。
- OAuth のトークンの交換（kanata の `Rewrite`）。towa-broker では作らず、`UNIMPLEMENTED` のままにする。マシンの中でのログインは、towa の外の broker が受け持つ（[外の broker への約束と API](broker-api.md)）。
- 鍵が共通鍵なので、towa-api を乗っ取られると値を読まれる（ADR 6）。

### 段階 1e で作っていないもの

- ADR 5 の「egress の Principal の個人の Credential を持つマシンは、egress の Principal だけが操作できる」。段階 2f で、マシンの共有の一覧として作った（[マシンを操作できる人](sharing.md)）。
- Principal の無効化と Project からの脱退で割り当てが外れたときのイベント。割り当ては組み立てで外れるが、`machine.egress_changed` は出ない。
- `GET /machines/{id}/egress` の kanata の `effective` と `reach`。今は、マシンの欄と、ノードに送る割り当て（`effective`）を返す。
- 結びつけのときの `reach_growth` の確認（ADR 5 では Credential の持ち主が確認する）。今は、持ち主が自分で結びつけることを同意とみなし、確認を求めない。
- 持ち主が Project を抜けた個人の Credential は、マシンの欄に残る。配られないが、持ち主が戻ると確認なしに再び配られる。
- 段階 1e より前に作ったトークンは、`credentials:write` と `egress:grant` を持たない。必要なら作り直す。
- イベントの保存期間。拒否のイベントは、主体ごとに一度に読んだ分のうち 20 件までを書き、残りは `egress.denials_suppressed` の件数にまとめるが、イベントの行は消さない。

## 決めたこと

2026-12-10 に、[egress の設定がマシンにどう効くか](egress-config.md#決めていないこと) の未決の事項と kanata の動かし方を次のように決めた。

- **kanata の動かし方**：towa-node とは別のサービス（上の「kanata の動かし方」）。
- **ruleset を誰が書けるか**：当面は運用者だけ（`operator`）。Project 固有のシークレットなどを後で入れるときに、見直すことがある。
- **コードで持つか、画面で持つか**：towa の API が唯一の正である。運用者は手元のファイルを CLI で API に送ってよいが、towa はリポジトリと同期しない。画面からの編集は作らない。
- **期限つきの許可の上限**：上限を設けず、期限を省くとマシンの削除まで続く。
  2026-12-17 に改めた（レビューの S47）。運用者は towa-api の設定の `max_grant_secs` で上限を決められる。決めたときは、期限のない許可と、今から上限より先の期限の許可を `400`（`INVALID_SPEC`、欄 `expires_ms`）で断る。期限を上限まで縮めはしない。承認者が決めた期限と違う許可ができてしまうためである。上限を決める前に作った期限のない許可は、そのままマシンの削除まで続く。決めなければ、これまでどおり上限はない。
