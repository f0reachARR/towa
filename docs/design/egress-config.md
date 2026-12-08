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
- 同じ宛先の同じヘッダーに書く inject rule を、一台のマシンに効く二つの ruleset が持つ場合は、towa が拒否する。kanata には今この警告がないので、kanata の検証に警告を足すことを検討する（kanata は同じ持ち主のリポジトリである）。

この約束のもとでは、マシンに何が許されているかは「profile と追加の ruleset の規則の和。deny が勝つ」で決まり、シークレットは「slot ごとに、マシンの割り当てがあればそれ、なければ profile のもの」で決まる。

### 変更がどこに効くか

| 変えるもの | 効く範囲 | いつ効くか |
| --- | --- | --- |
| EgressRuleset の中身 | その ruleset を profile か追加の ruleset に持つすべてのマシン | towa が各ノードの kanata に配った直後。開いている接続も次のリクエストから |
| EgressProfile の中身 | その profile を使うすべてのマシン | 同上 |
| マシンの egress の欄 | そのマシンだけ | 同上 |
| Credential の取り消し | その Credential を結びつけたすべてのマシン（割り当てを外す） | 同上 |
| 期限つきの許可の期限切れ | そのマシンだけ（towa が追加の ruleset から外す） | 期限の時刻のあとの最初の調停 |

ruleset と profile の変更は、適用の前に towa が kanata の `dry_run` を各ノードにかけ、影響を受けるクライアントをマシンに読み替えて返す。
`reach_growth` が空でない変更と、上の約束に反する変更は、確認か拒否にする。
ただし、同じ secret を同じホストの別のヘッダーに書く変更は `reach_growth` に出ない（項目 9）ので、Credential と slot の組み合わせの確認は towa が自分で行う。

### towa の API で見せるもの

上位層と運用者が、層を辿らずにマシンの egress を把握できるように、towa は次を提供する。
どれも towa の権限モデルで守り、kanata の管理 API を直接は見せない。

- `GET /machines/{id}/egress`：マシンの egress の欄、kanata の `effective`（規則と出どころ）、`reach`（シークレットの届く先、名前だけ）を一度に返す。
- `POST /machines/{id}/egress:evaluate`：あるリクエストが通るか、どの規則で決まるか。
- EgressRuleset と EgressProfile の変更の `dry_run`：影響を受けるマシンと、シークレットの届く先の増加。
- egress の資源の変更履歴：towa の DB の世代として持ち、イベントとして記録する。
- 拒否のイベント：kanata のログの、決めた規則と理由をそのまま載せる。
