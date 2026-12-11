# マシンの外でのログイン（段階 2g）

利用者が GitHub に、マシンの外でログインし、マシンの中ではそのトークンを本物を持たずに使う。
ログインには GitHub App の device flow を使い、towa-api が行う。
得たトークンは Credential の値として towa-broker の鍵で封じて置き、期限の前に towa-api が更新する。

device flow をマシンの中で行わないのは、ログインの途中で、本物の `device_code` がゲストに入るためである。
ゲストのプログラムがこれを外へ持ち出すと、外でトークンを受け取れてしまう（kanata の broker v2 の設計、`docs/design/broker-v2.md` の「Device flow」）。
towa-api が行えば、`device_code` はマシンに入らない。
利用者が見るのは、ブラウザに入れる短いコード（`user_code`）だけである。

## ログインの相手（OAuth App の資源）

運用者が、ログインの相手を **OAuth App** の資源として登録する。

| 操作 | パス | 権限 |
| --- | --- | --- |
| 登録、読む、消す | `PUT`、`GET`、`DELETE /v1/oauth-apps/{name}` | 運用者（読むのは、ログインできる人すべて） |
| 一覧 | `GET /v1/oauth-apps` | 同じ |

- **本文**：
  - `client_id`：GitHub App（か OAuth App）の client ID。
  - `device_authorization_url`：既定は `https://github.com/login/device/code`。
  - `token_url`：既定は `https://github.com/login/oauth/access_token`。
  - `slot`：トークンを入れる `<ruleset>.<slot>`。その slot の値の field（`fields` を持たない slot では `value`）に、アクセストークンを入れる。
  - `field`：`fields` を持つ slot で、アクセストークンを入れる field の名前。
- **client secret は持たない**：device flow で得たトークンは、client secret なしで更新できる。
- **エンドポイント**：テストと e2e では、エンドポイントを偽の GitHub に向ける。運用者が `https` 以外を指定できるのは、設定の `[logins] allow_http = true` のときだけである。
- **使い道**：運用者は、GitHub の API と git に、その slot のアクセストークンを入れる ruleset を別に登録する（例：`api.github.com` の `authorization` ヘッダー）。マシンの中の `gh` や `git` は、そのプレースホルダーを使う。

## ログイン

1. 利用者が `POST /v1/logins` に `{"app": "github"}` を送る。towa-api は OAuth App の `device_authorization_url` に client ID を送り、`device_code` と `user_code` を受け取る。
2. towa-api は、`device_code` を towa-broker の鍵で封じて DB に置き、ログインの資源を作る。応答には、`id`、`user_code`、`verification_uri`、`expires_ms` を載せ、`device_code` は載せない。
3. 利用者が、ブラウザで `verification_uri` を開き、`user_code` を入れて許可する。
4. towa-api は、常駐の処理で `token_url` を問い合わせ続け、許可されるとトークンを受け取る。問い合わせの間隔は、GitHub が返す `interval` 以上空け、`slow_down` を受けたら 5 秒延ばす。呼び出し元が待っていなくても、ログインは完了する。
5. 完了すると、Credential を作る（ログインし直しのときは、値を差し替える）。

- **資源**：`GET /v1/logins/{id}` で、`state`（`pending`、`completed`、`denied`、`expired`、`failed`）と、完了したときの `credential` を読める。読めるのは、ログインを始めた本人（権限の元）と運用者だけである。
- **誰の Credential になるか**：既定では、ログインを始めた人の個人の Credential になる。`project` を渡すと Project の共有の Credential になり、それにはその Project の admin が要る。共有アカウントでのログインは、Project の admin が行う。
- **ログインし直し**：`credential` に既存の Credential を渡すと、完了したときに、その値とトークンを差し替える。マシンへの結びつけはそのまま残る。差し替えられるのは、その Credential を取り消せる人（持ち主か、運用者）だけで、取り消した Credential には使えない。Credential の OAuth App は変えられない。
- **マシンのトークン**：ログインを始められない（`403`）。マシンの中のエージェントは、人の代わりにログインできない。
- **CLI**：`towa credential login APP [--project P] [--credential ID]` は、コードと URL を表示し、完了まで `GET /v1/logins/{id}` を読んで待つ。
- **イベント**：`credential.login_started`、`credential.login_completed`（Credential の ID）、`credential.login_failed`（理由）。個人のログインのイベントは、Project を持たない。

## 保管

- **値**：アクセストークンは、今までの Credential の値（`credential_values`）に、slot の field として入れる。towa-broker の `Resolve` は、今までどおりこれを返す。
- **ログインの状態**：`credential_logins` の表に、Credential ごとに一行置く。OAuth App の名前、refresh token（封じて置く）、アクセストークンの期限、更新の失敗の記録、更新の借用を持つ。
- **封**：refresh token と `device_code` の封の関連データには、行の ID を含める。別の行に移しても開かない。

## 更新

- **いつ**：towa-api の常駐の処理が、アクセストークンの期限の 10 分前から更新する。GitHub App のアクセストークンは 8 時間で切れる。
- **どう**：`token_url` に、`grant_type=refresh_token`、client ID、refresh token を送る。GitHub は更新のたびに refresh token も替えるので、新しい値をアクセストークンと一緒に、同じトランザクションで書く。
- **一つずつ**：複数の towa-api が動いていても、Credential ごとに借用（60 秒）を持つ一つだけが更新する。Webhook の送信と同じ形である。
- **期限のないトークン**：応答に `expires_in` がなければ（GitHub の OAuth App）、更新しない。
- **失敗**：
  - 一時的な失敗（応答がない、`5xx`）は、間隔を倍にしながら試し直す。
  - refresh token が使えない（`bad_refresh_token` など）と分かったら、ログインを `expired` にし、`credential.login_expired` を出す。アクセストークンの期限が過ぎたら、towa-broker は値を返さない（理由 `login-expired`）。ログインし直せば戻る。
- **towa-broker の答え**：値に `expires_at`（アクセストークンの期限）を付ける。kanata は、期限の 60 秒前より後には値をキャッシュしない。`ttl` も、期限までの時間より長くしない。

更新で refresh token が替わったあと、新しい値を DB に書く前に towa-api が落ちると、そのログインは失われる。
GitHub では、古い refresh token が使えなくなるためである。
この場合はログインし直してもらう（`credential.login_expired` で知らせる）。

## 外への通信

towa-api は、OAuth App のエンドポイントに直接つなぐ（kanata を通さない）。
宛先は運用者が登録したものだけで、利用者の入力から URL を作らない。
リダイレクトはたどらない。

## 作らないもの

- client secret を要するログイン（web application flow）。
- マシンの中でのログイン（段階 2h）。
- GitHub 以外の device flow の相手。形は一般の device flow（RFC 8628）に合わせるが、確かめるのは GitHub だけである。
- refresh token の取り消し（GitHub への revoke）。Credential を取り消すと、towa の持つ値を消すだけである。
