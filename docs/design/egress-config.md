# egress の設定がマシンにどう効くか

chloe では、egress の方針の層が「ゲートウェイ、持ち主、ワークスペース」で固定され、シークレットのための規則も方針の末尾に暗黙に足されていた（[教訓 6](../lessons-from-chloe.md#6-方針の層が持ち主の種類に固定されている)）。
その結果、あるマシンに何が許されているかを知るには、層をすべて辿って頭の中で重ねる必要があり、変更がどこまで効くかも読みにくかった。

この文書は、kanata が ruleset と secret をクライアントにどう効かせるかを確かめたうえで、towa がそれをどう使えば同じ状態を避けられるかを定める。
kanata の挙動は、kanata の文書（`docs/configuration.md`、`docs/api.md`）と、PoC の[項目 6](poc/06-kanata.md)、[項目 9](poc/09-kanata-secret-change.md) で確かめたものである。

## kanata の合成の仕組み

### 資源

| 資源 | 持つもの |
| --- | --- |
| secret source | 値の取り出し先（1Password、AWS、broker など） |
| secret | secret source の中の値への参照。値そのものは持たない |
| ruleset | 通信の規則（allow、deny、restrict、relay）、slot（プレースホルダーの形）、inject rule（slot の値をどの宛先のどこに書くか） |
| profile | ruleset の並び、slot ごとの secret の割り当て、mode（enforce か monitor）、拒否のときの `hint` |
| client | 送信元アドレス、profile を一つ、追加の ruleset の並び、slot ごとの割り当ての上書き、期限 |

クライアントに効く設定の段は、profile と client の二つしかない。
profile が別の profile を継承する仕組みはない。

### 通信の判定は順序に依存しない

クライアントに効く規則は、profile の ruleset と、client の追加の ruleset に含まれる規則の和である。
判定は次の順で決まり、ruleset の並び順や規則の書き順では変わらない。

1. 当てはまる deny があれば拒否する。restrict がある宛先で、restrict が挙げていない method や path も拒否する。
2. そうでなく、当てはまる allow があれば通す。inject rule は、同じ宛先への allow を自動で持つ（derived allow）。
3. どれにも当てはまらなければ拒否する（`not-allowed`）。

このため、規則を足したときの効果は「その allow で通るものが増える」か「その deny で拒否されるものが増える」のどちらかで、ほかの規則との前後関係を考える必要がない。

### 順序が効くのは二か所だけ

- **inject rule**：同じヘッダーやパラメーターに書く inject rule が複数当てはまると、並びの最初のものが書く。並びは、profile の ruleset、client の追加の ruleset の順である。
- **rewrite rule**：当てはまる最初のものがリクエストを持つ。

### slot の割り当ては slot ごとの置き換え

- slot は ruleset に属し、名前は `<ruleset>.<slot>` である。
- profile が slot ごとに secret を割り当てる。client の `secrets` は、その slot の割り当てを丸ごと置き換える（混ぜない）。空の並びを書くと割り当てを外す。
- 割り当てのない slot の inject rule は働かず、プレースホルダーも発行されない。
- プレースホルダーはクライアントと slot の組ごとに発行され、割り当てを外して戻しても同じ値が戻る。消えるのはクライアントを消したときである（項目 9）。

### 変更はすぐに効く

設定の変更は、検証を通ったら新しい世代として適用され、開いている接続も含めて次のリクエストから効く（項目 9）。
適用の前に `?dry_run=true` か `POST /v1/validate` で、影響を受けるクライアント（`affected_clients`）、シークレットが届く宛先が増えるか（`reach_growth`）、警告（`rule-ineffective`、`unassigned-slot` など）を得られる。

### 効いている設定を見る手段

| API | 分かること |
| --- | --- |
| `GET /v1/clients/{name}/effective` | クライアントに効いているすべての規則と、それぞれの出どころ（どの ruleset の何番目か、どの inject rule から生じたか） |
| `GET /v1/clients/{name}/reach` | シークレットごとに、本物の値が書かれうる宛先（名前だけで、値は出ない） |
| `POST /v1/evaluate` | あるリクエストが通るか、なぜか、どの規則で決まったか、何が差し込まれるか |
| `GET /v1/history`、`POST /v1/rollback` | 誰がいつ何を変えたかと、過去の世代への戻し |
| `GET /v1/logs?decision=blocked` | 実際に拒否されたリクエストと、決めた規則と理由 |

PoC で、profile `poc` と追加の ruleset `dockerhub` を持つクライアントの `effective` を取ると、規則が一列に並び、それぞれに出どころが付いていた（抜粋）。

```json
{ "profile": "poc", "rulesets": ["poc", "dockerhub"],
  "rules": [
    { "id": "poc/allow/0",        "ruleset": "poc",       "hosts": ["example.com"], "action": "allow" },
    { "id": "poc/inject/0/allow", "derived_from": ["poc/inject/0"], "hosts": ["postman-echo.com"], "action": "allow" },
    { "id": "dockerhub/allow/0",  "ruleset": "dockerhub", "hosts": ["registry-1.docker.io", "..."], "action": "allow" } ] }
```

同じクライアントの `reach` は、`poc-token` の値が `postman-echo.com:443` にだけ書かれうることを、`evaluate` は `www.google.com` が `not-allowed` で拒否されることを返した。

## towa での使い方

kanata の仕組みは、それ自体では層が浅く、判定も順序に依存しない。
階層が深くなるとすれば、towa が kanata の上に独自の層を重ねたときである。
そこで、towa は次の約束を守る。

### kanata の資源をそのまま持つ

towa の egress の資源は、kanata の資源と一対一に対応させ、towa の DB に正を持って各ノードの kanata にそのまま配る（[ADR 2](../adr/0002-egress-identity.md)）。

| towa の資源 | kanata の資源 |
| --- | --- |
| EgressRuleset | ruleset |
| EgressProfile | profile |
| Credential（[ADR 5](../adr/0005-principal-egress.md)） | secret（と、必要なら secret source） |
| Machine の egress の欄 | client |

「Project の層」「Principal の層」のような、kanata にない段は作らない。
規則のテンプレート（Principal の属性を規則に流し込む仕組み）も作らない。

### マシンの egress は三つの明示的な参照だけで決まる

マシンの egress の欄は、次の三つだけを持つ。

```yaml
egress:
  profile: web-dev              # Project が許す EgressProfile から一つ
  rulesets:                     # 追加の EgressRuleset（並びは inject の優先順位）
    - name: dockerhub
    - name: grant-7f3a          # 期限つきの許可
      expires_at: 2026-12-09T03:00:00Z
  credentials:                  # slot ごとの割り当て
    github.token: cred_alice_github
```

towa は、この欄からそのまま kanata の client を作る（`profile`、`rulesets`、`secrets` に写すだけ）。
マシンの作成のときに Project の既定の profile を使った場合も、その名前をマシンの欄に書き込む。
後から Project の既定が変わっても、既存のマシンの profile は変わらない。
変えたいときは、マシンの欄を明示的に書き換える。

profile と ruleset は参照なので、その中身を変えると、それを参照するすべてのマシンに効く。
これは kanata の profile と ruleset の意味そのものであり、効く範囲は次の節の表のとおり決まる。

### 順序が効く場面を作らない

順序が効くのは inject rule と rewrite rule だけなので、towa はそれらが重ならないようにする。

- 期限つきの許可（[計画](../plan.md#責務の線引き)の承認の流れ）の ruleset は、allow だけを持つ。inject rule も deny も持たないので、足しても外しても、通る宛先が増減するだけである。
- Credential は、登録のときに `<ruleset>.<slot>` を一つ決める。マシンに Credential を結びつけるとき、その ruleset がマシンの profile か追加の ruleset に入っていなければ拒否する（towa が ruleset を黙って足すことはしない）。
- 同じ宛先の同じヘッダーに書く inject rule を、一台のマシンに効く二つの ruleset が持つ場合は拒否する。当てはまる範囲が重なる rewrite rule も同じく拒否する。kanata の検証がこの重なりを警告として返すようにし（[kanata への要望](kanata-requests.md)）、towa はその警告を誤りとして扱う。

この約束のもとでは、マシンに何が許されているかは「profile と追加の ruleset の規則の和。deny が勝つ」で決まり、シークレットは「slot ごとに、マシンの割り当てがあればそれ、なければ profile のもの」で決まる。

### 変更がどこに効くか

| 変えるもの | 効く範囲 | いつ効くか |
| --- | --- | --- |
| EgressRuleset の中身 | その ruleset を profile か追加の ruleset に持つすべてのマシン | towa-node が各ノードの kanata に設定の全体を適用した直後。開いている接続も次のリクエストから |
| EgressProfile の中身 | その profile を使うすべてのマシン | 同上 |
| マシンの egress の欄 | そのマシンだけ | 同上 |
| Credential の取り消し | その Credential を結びつけたすべてのマシン（割り当てを外す） | 同上 |
| 期限つきの許可の期限切れ | そのマシンだけ（towa-node が追加の ruleset から外す） | 期限の時刻に towa-node が外す。towa-api が止まっていても外れる |

ruleset と profile の変更は、適用の前に towa が kanata の `dry_run` を各ノードにかけ、影響を受けるクライアントをマシンに読み替えて返す。
（2026-12-17 の注：この形は採らなかった。towa-api が kanata の検証のライブラリで、組み立てた設定を自分で検証する。ノードが止まっていても変更を受け付けるためである。[egress の作り](egress.md)）
`reach_growth` が空でない変更と、上の約束に反する変更は、確認か拒否にする。
同じ secret を同じホストの別のヘッダーに書く変更は、今の kanata では `reach_growth` に出ない（項目 9）。kanata がこの変更も報告するように足す（[kanata への要望](kanata-requests.md)）。

### towa の API で見せるもの

上位層と運用者が、層を辿らずにマシンの egress を把握できるように、towa は次を提供する。
どれも towa の権限モデルで守り、kanata の管理 API を直接は見せない。

- `GET /machines/{id}/egress`：マシンの egress の欄、kanata の `effective`（規則と出どころ）、`reach`（シークレットの届く先、名前だけ）を一度に返す。今は、マシンの欄と、ノードに送る割り当て（`effective`）だけを返す。kanata の `effective` と `reach` は作っていない。
- `POST /machines/{id}/egress:evaluate`：あるリクエストが通るか、どの規則で決まるか。
- EgressRuleset と EgressProfile の変更の `dry_run`：影響を受けるマシンと、シークレットの届く先の増加。今は作っていない。変更の要求が、増える届く先（`reach_growth`）を返して確認を求める。
- egress の資源の変更履歴：towa の DB の世代として持ち、イベントとして記録する。
- 拒否のイベント：kanata のログの、決めた規則と理由をそのまま載せる。

## 利用者から見た管理の流れ

上の約束のもとで、誰が何を触るかを想定する。
普段の作業では、ほとんどの人が規則そのものを書かない形を目指す。

| 役割 | 触るもの | 頻度 |
| --- | --- | --- |
| 運用者（基盤の管理者） | EgressRuleset と EgressProfile の中身 | まれ |
| Project の持ち主 | その Project で選べる profile、既定の profile、Project で共有する Credential | まれ |
| 利用者（人、Slack や Web の上位層） | マシンを作るときの profile の選択と、自分の Credential の結びつけ | マシンを作るたび（多くは既定のまま） |
| 承認者 | 拒否されたアクセスへの期限つきの許可 | その都度 |

### 運用者は ruleset と profile をコードで持つ

ruleset と profile は数が少なく、変更の影響が広い。
そこで、ファイルとしてリポジトリに置き、レビューを通してから towa の CLI で適用する形を想定する。

```toml
# egress/rulesets/github.toml
[slots.token]
placeholder = "ghp_{id}"
hints = { env = ["GH_TOKEN"] }

[[allow]]
hosts = ["github.com", "api.github.com", "codeload.github.com"]

[[inject]]
slot = "token"
hosts = ["api.github.com", "github.com"]
header = "authorization"
```

```toml
# egress/profiles/web-dev.toml
rulesets = ["base", "github", "npm", "pypi"]
hint = "Slack の #agent-access で許可を依頼してください"
```

```text
$ towa egress diff egress/
ruleset npm: allow に registry.yarnpkg.com を追加
  影響するマシン: 42 台（profile web-dev: 40、追加の ruleset: 2）
  シークレットの届く先の増加: なし
$ towa egress apply egress/
```

判定は順序に依存しないので、運用者が見るのは「この ruleset を変えると、どのマシンで何が通るようになるか」だけである。

### Project の持ち主は選べる profile を決める

```yaml
project: team-a
egress:
  allowed_profiles: [web-dev, data-science]
  default_profile: web-dev
  shared_credentials: [cred_team_a_npm]   # Project のメンバーなら誰のマシンでも使える
```

Project の持ち主は規則を書かず、運用者が用意した profile から選ぶ。

### 利用者は既定のまま使い、自分の Credential だけ足す

多くの利用者は、何も指定せずにマシンを作る（Project の既定の profile になる）。
自分の権限で GitHub に push したいときだけ、自分の Credential を結びつける。

```text
# 一度だけ：上位層の画面で GitHub と連携すると、Credential が登録される
# マシンを作るとき
$ towa machine create --credential github.token=cred_alice_github
```

slot の名前（`github.token`）は利用者に見せず、上位層が「自分の GitHub として動く」のような選択肢に読み替える。

### 承認者は期限つきで許可し、繰り返すものは ruleset に上げる

日常で最も多い操作はこれだと想定する。

1. エージェントの通信が拒否される。拒否の応答には profile の `hint` が出る。
2. towa が拒否のイベントを出し、上位層が承認者に「マシン m-123 が registry.yarnpkg.com へのアクセスを求めています［1 時間許可］［拒否］」のように尋ねる。
3. 承認されたら、上位層が towa の API で、allow だけを持つ期限つきの ruleset をそのマシンに足す。
4. エージェントが再試行する。

同じ宛先への許可が繰り返されるなら、運用者がそれを ruleset に書き、profile に入れる。
期限つきの許可はその場の判断、ruleset は恒久的な方針という役割分担である。
許可はイベントとして残るので、よく許可される宛先を集計して ruleset の候補にできる。

### 通らない理由を調べる

```text
$ towa machine egress m-123
profile: web-dev
追加の ruleset: grant-7f3a（あと 42 分）
Credential: github.token = cred_alice_github
効いている規則:
  base/allow/0        *.ubuntu.com           allow
  github/allow/0      api.github.com, ...    allow
  npm/allow/0         registry.npmjs.org     allow
  grant-7f3a/allow/0  registry.yarnpkg.com   allow（期限つき）
シークレットの届く先:
  cred_alice_github → api.github.com:443, github.com:443

$ towa machine egress m-123 evaluate https://pypi.org/simple/
blocked: not-allowed（当てはまる allow がない）
```

一台のマシンに効いているものが、層を辿らずに一画面で分かる。

### 決めていないこと

- **ruleset を誰が書けるか**：運用者だけにするか、Project の持ち主にも Project 専用の ruleset を書かせるか。書かせる場合は、inject rule を持たない ruleset（allow と deny だけ）に限る。ruleset を書ける者は、シークレットを任意の宛先に送れるためである（kanata の `docs/deployment.md` の「Who may change what」）。
- **コードで持つか、画面で持つか**：towa の API が唯一の正なので、どちらからも変えられる。両方を許すとリポジトリと実際の設定がずれるので、最初はどちらか一方に決める。
- **期限つきの許可の上限**：「マシンが消えるまで」を許すか、最長の期限を Project ごとに決めるか。

この三つは 2026-12-10 に決めた（[egress](egress.md#決めたこと)）。許可の上限は、2026-12-17 に、運用者が全体で一つ決める形に改めた。上の「Project の持ち主は選べる profile を決める」は、`allowed_profiles` と `allowed_rulesets` として入れた（[egress](egress.md#api-の資源)）。
