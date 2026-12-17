# 5. マシンの egress に、誰のために動いているかを反映する

- 状態：承認（2026-12-08 と 2026-12-10 に改訂。末尾の「改訂の記録」）
- 日付：2026-12-08

## 背景

Slack や Web からエージェントを呼ぶと、マシンを作るのは上位層のサービスだが、作業は特定の人のために行われる。
その人の GitHub のトークンで push したい、その人が見られるリポジトリにだけ届くようにしたい、という要求が生じる。
[ADR 2](0002-egress-identity.md) の設計では、egress の設定は Project の単位でしか決められず、誰のための作業かを反映できない。

一方で、chloe は方針の層を「ゲートウェイ、持ち主、ワークスペース」に固定し、持ち主の種類ごとに規則を重ねたために、組み合わせの自由を失った（[教訓 6](../lessons-from-chloe.md#6-方針の層が持ち主の種類に固定されている)）。
Principal の層を固定の段として足すと、同じ失敗を繰り返す。

kanata の性質のうち、ここで使うものは次のとおりである。

- クライアントは、profile に加えて、自分だけの `rulesets`（profile のものの後ろに足す）と `secrets`（slot ごとに profile の割り当てを置き換える）を持てる。
- `grpc` の secret source は、外部の broker に値を問い合わせる。broker が受け取るのは、secret の `ref`、クライアントの名前、inject rule がリクエストから取り出したキー、そのクライアントの slot のプレースホルダーだけである（kanata の `docs/configuration.md`）。
- ruleset、profile、secret を書ける者は、kanata が読める任意の値を、任意の宛先に送れる（kanata の `docs/deployment.md` の「Who may change what」）。

## 決定

### マシンの egress の Principal

マシンは作成のときに、**egress の Principal**（誰のために動くか）を一つ記録する。

- 既定では、作成に使ったトークンの委任の元である。上位層のサービスが利用者の代わりに作れば、その利用者になる。
- egress の Principal は、マシンの削除まで変えない。動いているプロセスは、前の Principal の資格情報で取った状態（clone したリポジトリ、ログインしたセッション）を持ち続けるので、途中で変えると、別の人の権限で作業が続いてしまう。
- フォークした子の egress の Principal は、フォークを要求した呼び出し元の委任の元である。親の Principal の資格情報は、子に引き継がない。
- kanata のクライアントの名前は、マシンの不透明な ID のままにする。名前は assertion の `sub` やログに出るので、人を表す値を入れない。

### 資格情報は Principal が持ち、マシンに明示的に結びつける

**Credential** は、Principal が持つ資格情報への参照である。
値は towa の DB に置かず、secret source（1Password、AWS の Secrets Manager、後述の broker）を参照する。

- Credential は、どの ruleset の、どの slot に使えるかを、登録のときに決める。宛先を決めるのは ruleset の inject rule なので、Credential の持ち主が値の行き先を変えることはできない。
- ruleset を書く権限は、運用者などの別のスコープに限る。Principal の属性を規則やシークレットの選択に流し込む仕組み（規則のテンプレート）は持たない。属性を書き換えられる者が、宛先を変えられることになるためである。
- マシンの作成のときに、呼び出し元は使う Credential を明示的に並べる。towa はそれを、kanata のクライアントの `secrets` に変換する。同じ slot に二つの Credential が当たれば、作成を拒否する（優先順位で黙って片方を選ばない）。
- 使えるのは、egress の Principal 自身の Credential と、Project が共有している Credential だけである。

Credential を結びつけると、その値が届く宛先が増えるので、ADR 2 の `reach_growth` の確認の対象になる。
確認するのは Credential の持ち主である（上位層は、最初に一度だけ同意を取る形にしてよい）。

### 方針の合成は、層の種類で決めない

マシンの kanata のクライアントは、次の三つから towa が組み立てる。

- profile：マシンの作成のときに、Project が許すものから選ぶ。
- 追加の ruleset：マシンの作成のときに明示し、ADR 2 の期限つきの許可もここに足す。
- slot の割り当て：上で述べた Credential。

どれもマシンに明示的に結びつけた参照であり、「Principal の層」「Project の層」のような固定の段はない。
さらに、次を約束にする（詳しくは [egress の設定がマシンにどう効くか](../design/egress-config.md)）。

- profile は作成のときにマシンの欄に名前で書き込み、Project の既定が後から変わっても追従しない。
- 期限つきの許可の ruleset は allow だけを持つ。
- Credential の ruleset がマシンの profile か追加の ruleset に入っていなければ、結びつけを拒否する（towa が ruleset を黙って足さない）。
- 一台のマシンに効く二つの ruleset が、同じ宛先の同じヘッダーに書く inject rule を持つ場合は拒否する。当てはまる範囲が重なる rewrite rule を持つ場合も拒否する。

こうすると、kanata の中で順序が効く場面（inject rule と rewrite rule）が生じず、マシンに許されていることは「規則の和。deny が勝つ」だけで決まる。
誰が何を結びつけてよいかは、towa の権限モデルで決める。

### マシンを使う人と egress の Principal が違う場合

Session と exec は、egress の Principal ではない人も使える。
その人は、マシンの中で egress の Principal の資格情報を使えてしまう。

そこで、egress の Principal の Credential を持つマシンは、egress の Principal（と、その委任を受けたトークン）だけが操作できるようにする。
ほかの Principal に操作させるには、egress の Principal が明示的に共有する。
Project が共有する Credential だけを持つマシンは、Project の権限に従う。

### 権限が変わったとき

Credential の取り消し、Principal の無効化、Project からの脱退があると、towa はそれを使っているマシンの kanata のクライアントから割り当てを外す。
suspended のマシンでは、復元の前に結びつきを確かめ直す。
割り当てを外したときは、イベントを出す。

### broker で使うときに確かめる

段階 2 で、towa が kanata の `grpc` の secret source として broker（towa-broker）を持つ。

- broker は、クライアントの名前からマシンを引き、そのマシンに Credential が結びついているかを、問い合わせのたびに確かめる。kanata の設定に誤りがあっても、別のマシンに値は渡らない。
- kanata は broker への問い合わせを、クライアントごとに毎秒 20 回（瞬間的に 40 回、同時に 8 本）までに制限している。`ttl` を 0 にして毎回問い合わせると、この上限に当たる。そこで、broker は短い `ttl` を返し、Credential を取り消したときは towa が設定を配り直す。kanata は、クライアントの定義が変わるとそのクライアントのキャッシュを捨てるので、取り消しは配り直した時点から効く。
- 利用者ごとの OAuth のトークンを、上位層が登録して broker から渡せる。kanata の rewrite rule を使えば、マシンの中で OAuth のログインを行っても、本物のトークンはゲストに入らない。

段階 1 では、broker を使わず、secret source を参照する Credential だけを扱う。

### 届いた先で、誰の作業かを確かめる

社内のサービスは、kanata の assertion（`x-kanata-assertion`）の `sub` でクライアント、つまりマシンを確かめられる。
ただし、assertion が付くのは `route = { to = "https://...", assertion = true }` の規則で送ったリクエストだけで、ふつうの allow で通したリクエストには付かない。WebSocket にも付かない。assertion を使いたいサービスへの通信は、そのサービスへの route を持つ ruleset で通す。
そのマシンの egress の Principal を知りたいサービスのために、towa の API で引けるようにする（それ専用のスコープを持つトークンに限る）。

## 結果

- マシンの作成の API が、egress の Principal、profile、追加の ruleset、Credential を受け取る。
- 個人の Credential を持つマシンは共有が明示的になり、Slack のチャンネルで複数人が同じマシンを使う形では、Project が共有する Credential を使うことになる。
- 個人の Credential を static な secret として各ノードの kanata に配ると、そのノードの kanata が値を読めるようになる。配るのは、その Credential を使うマシンがいるノードだけにする。

## 段階 0 の結果

PoC の[項目 9](../design/poc/09-kanata-secret-change.md) で、動いているクライアントの `secrets` を変えたときの振る舞いを確かめた。

- 割り当ての追加と削除は、開いている接続も含めて、次のリクエストから効いた。Credential の取り消しは、towa が kanata に配った時点で効く。
- 割り当てを外しても、クライアントのプレースホルダーは消えず、結びつけ直すと同じ値が戻った。ゲストのプロセスを起動し直す必要はない。
- 同じ secret を同じホストの別のヘッダーに書く変更は、`reach_growth` に出なかった。kanata がこの変更も報告するように足す（[kanata への要望](../design/kanata-requests.md)）。

利用者から見た管理の流れは、[egress の設定がマシンにどう効くか](../design/egress-config.md#利用者から見た管理の流れ)に書いた。

## 改訂の記録

2026-12-08、設計レビューの指摘を受けて次を直した。

- assertion が route の規則に限られ、WebSocket に付かないことを書いた。
- broker の問い合わせの上限に合わせて、`ttl` を 0 にせず、短い `ttl` と取り消し時の配り直しを組み合わせることにした。
- 順序が効く場面を作らないための拒否に、rewrite rule の重なりを足した。

2026-12-10、[ADR 6](0006-machine-authority-and-broker.md) で、マシンの中のエージェントが別のマシンを作れるようにした。

- マシンを作る呼び出し元に、マシン自身（マシンのトークン）が加わった。子の egress の Principal は、マシンのトークンの委任の元、つまり親の egress の Principal になり、フォークについての決定と一致する。
- マシンが作った子は、親が結びつけている Credential の中からだけ Credential を選べる。フォークの子に親の資格情報を引き継がないという決定は変えない（マシンが作る子でも、黙って引き継ぐことはなく、選んだものだけを結びつける）。
- broker が値を持ち、towa-api と towa-broker が共通鍵で暗号化して置くことにした。

2026-12-11、「マシンを使う人と egress の Principal が違う場合」の決定を、マシンごとの共有の一覧で実現することにした（[マシンを操作できる人](../design/sharing.md)）。

- 個人の Credential を持つマシンの共有を許さず、共有のマシンには Project が共有する Credential だけを結びつける。共有したまま個人の Credential を使わせる形は作らない。
- 子孫のマシンは、根のマシンの一覧に従う。親のマシンのトークンは子孫に届くので、親と子で別の一覧を持っても守れないためである。

2026-12-17、取り消しのときに kanata の `POST /v1/secrets/{name}/refresh` を呼ぶという記述を、実装に合わせて改めた。towa はこれを呼ばず、kanata がクライアントの定義の変更でそのクライアントのキャッシュを捨てることに頼っている。
