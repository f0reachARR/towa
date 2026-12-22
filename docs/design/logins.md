# マシンの外でのログイン（段階 2g）

> 2026-12-22 に、このログインを towa の外の broker に移すことを決めた（[ADR 6](../adr/0006-machine-authority-and-broker.md#改訂の記録)）。
> 最初の上位アプリを作るまでは今の実装を使い、機能を足さない。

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
| 登録、読む、消す | `PUT`、`GET`、`DELETE /v1/oauth-apps/{name}` | 運用者（読むのは、ログインできる人（`credentials:write`）と運用者） |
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
   その前に、ログインを始めた人がまだその Credential を持てるかを確かめ直す（下の「完了の時点の確かめ」）。

- **資源**：`GET /v1/logins/{id}` で、`state`（`pending`、`completed`、`denied`、`expired`、`failed`）と、完了したときの `credential` を読める。読めるのは、ログインを始めた本人（権限の元）と運用者だけである。本人のトークンでも、`credentials:write` を持ち、ログインが共有する Project に絞り込みで届くものに限る。
- **誰の Credential になるか**：既定では、ログインを始めた人の個人の Credential になる。`project` を渡すと Project の共有の Credential になり、それにはその Project の admin が要る。共有アカウントでのログインは、Project の admin が行う。
- **ログインし直し**：`credential` に既存の Credential を渡すと、完了したときに、その値とトークンを差し替える。マシンへの結びつけはそのまま残る。差し替えられるのは、その Credential を取り消せる人（持ち主か、運用者）だけで、取り消した Credential には使えない。
  Project の共有の Credential では、そのうえその Project の admin（`projects:admin`）が要る。
  持ち主か運用者であるだけでは足りないのは、共有の Credential を作るのに admin が要るのと揃えるためである。
  個人の Credential は、今までどおり持ち主か運用者が差し替えられる。Credential の OAuth App は変えられない。
- **途中のログインの数**：一人（権限の元）が同時に持てる `pending` のログインは 5 つまでで、それを超える `POST /v1/logins` は `409`（`FAILED_PRECONDITION`、`pending` に数）で断る。
  途中のログインは、それぞれコードの期限まで問い合わせ続けるためである。
  期限の過ぎたものは、片付けられる前でも数えない。
  数えるのは、GitHub に device code を求める前と、行を書くトランザクションの中の二度である。
  ただし、PostgreSQL で同時に来た要求は両方とも通りうる（行を押さえないので、上限は目安である）。
  冪等キーを同じにした送り直しは、上限にあっても最初の応答を返す。
- **マシンのトークン**：ログインを始められない（`403`）。マシンの中のエージェントは、人の代わりにログインできない。
- **CLI**：`towa credential login APP [--project P] [--credential ID]` は、コードと URL を表示し、完了まで `GET /v1/logins/{id}` を読んで待つ。
- **イベント**：`credential.login_started`、`credential.login_completed`（Credential の ID）、`credential.login_failed`（理由）。新しい Credential を作る完了は、`credential.created` も出す。更新できなくなると `credential.login_expired` を出す。更新の失敗が続いたままアクセストークンの期限が過ぎると `credential.login_refresh_failing`（OAuth App、最後の誤り、期限）を、その後に更新できると `credential.login_recovered` を、それぞれ一度だけ出す。個人のログインのイベントは、Project を持たない。

## 保管

- **値**：アクセストークンは、今までの Credential の値（`credential_values`）に、slot の field として入れる。towa-broker の `Resolve` は、今までどおりこれを返す。
- **ログインの状態**：`credential_logins` の表に、Credential ごとに一行置く。OAuth App の名前、refresh token（封じて置く）、アクセストークンの期限、更新の失敗の記録（回数、最後の誤り、`credential.login_refresh_failing` を出した時刻 `failing_ms`）、更新の借用を持つ。
- **封**：refresh token と `device_code` の封の関連データには、行の ID を含める。別の行に移しても開かない。

## 更新

- **いつ**：towa-api の常駐の処理が、アクセストークンの期限の 10 分前から更新する。GitHub App のアクセストークンは 8 時間で切れる。
- **どう**：`token_url` に、`grant_type=refresh_token`、client ID、refresh token を送る。GitHub は更新のたびに refresh token も替えるので、新しい値をアクセストークンと一緒に、同じトランザクションで書く。
- **一つずつ**：複数の towa-api が動いていても、Credential ごとに借用（60 秒）を持つ一つだけが更新する。Webhook の送信と同じ形である。
- **期限のないトークン**：応答に `expires_in` がなければ（GitHub の OAuth App）、更新しない。
- **失敗**：
  - 一時的な失敗は、ログインを終わらせない。
    応答がない、`429`、`5xx`、refresh token の封が今は開かない（towa-broker の鍵の入れ替え）、OAuth App がない、のどれも一時的な失敗とし、間隔を倍にしながら（上限 `max_backoff_secs`）、更新できるまで試し直す。
    DB が答えないときは、失敗を書けないので、行はそのままで次の周期（0.5 秒後）に試し直す。
    期限の前は、試し直しを期限より後にしない。
    トークンの相手や towa-api の外への通信が短いあいだ止まっただけで、すべてのログインが終わってはならないためである。
  - 失敗が続いたままアクセストークンの期限が過ぎると、towa-broker は値を返さない（理由 `login-expired`）。
    ログインは `active` のまま試し直しを続け、`credential.login_refresh_failing` を一度だけ出す。
    更新に成功するまで、二度は出さない。
    出したことは行の `failing_ms` に残すので、towa-api を起こし直しても、複数の towa-api が動いていても、一度だけである。
    期限の後に初めて試す場合（towa-api や DB が期限をまたいで止まっていた場合）も同じである。
  - その後に更新に成功すると、値を返すようになり、`credential.login_recovered` を一度だけ出す。
  - refresh token が使えない（`bad_refresh_token` など）と分かったら、ログインを `expired` にし、`credential.login_expired` を出す。アクセストークンの期限が過ぎたら、towa-broker は値を返さない（理由 `login-expired`）。ログインし直せば戻る。
- **ログインが終わるとき**：更新でログインを `expired` にするのは、トークンの相手が refresh token を断ったとき（下の「定まった断り」）と、refresh token がなく期限が来たときだけである。
- **towa-broker の答え**：値に `expires_at`（アクセストークンの期限）を付ける。kanata は、期限の 60 秒前より後には値をキャッシュしない。`ttl` も、期限までの時間より長くしない。

### 答えを失うとき

GitHub が更新に答えて refresh token を替えたのに、towa-api がその答えを DB に書けないと、そのログインは失われる。
GitHub では、古い refresh token が使えなくなるためである。
書けない場合は二つある。
一つは、書く前に towa-api が落ちる場合である。
もう一つは、DB が答えないまま借用の残り時間が尽きる場合である（下の「書き込みの試し直し」）。
どちらの場合も、行は更新の前のままなので、次の更新は古い refresh token で問い合わせ、GitHub に断られて、ログインは `expired` になる（`credential.login_expired` で知らせる）。
利用者には、ログインし直してもらう。

device flow の完了でも同じことが起こりうる。
トークンを受け取った後に書けないと、次の問い合わせは使い終えた device code で行うことになり、GitHub に断られて、ログインは `failed`（答えによっては `expired`）になる。

コミットの最中に時間が尽きた場合は、書けたかどうかを towa-api は知らない。
書けていれば、次の周期は新しい状態の行を読むので、何も失われない。
書けていなければ、上の二つと同じになる。

## 外への通信

towa-api は、OAuth App のエンドポイントに直接つなぐ（kanata を通さない）。
宛先は運用者が登録したものだけで、利用者の入力から URL を作らない。
リダイレクトはたどらない。

## 設定

```toml
[logins]
allow_http = false         # OAuth App のエンドポイントに http を許すか（試験と偽の GitHub のため）
refresh_before_secs = 600  # 期限の何秒前から更新するか
slow_down_secs = 5         # slow_down で延ばす秒数
timeout_secs = 10          # 一回の問い合わせの時間（上限 25 秒）
max_backoff_secs = 300     # 更新の試し直しの間隔の上限（上限 1 時間）
```

towa-api に `[broker]` がなければ、ログインは始められず（`400`）、常駐の処理も何もしない。

## 作るときに決めたこと

仕様が決めていなかったことを、次のように決めた。

- **更新の時刻**：期限の `refresh_before_secs` 前とするが、アクセストークンの寿命の半分より前にはしない。また、前の更新から 2 秒より前にはしない（寿命が 2 秒より短いトークンは期限の時刻に更新する）。寿命の短いトークン（試験の数秒のもの）で、常駐の処理が更新し続けないためである。
- **サーバーが返す時間の上限**：アクセストークンの `expires_in` は 1 年、device code の `expires_in` は 1 時間、`interval` は 300 秒で切る。次の問い合わせは、最初の一回も含めて、device code の期限より後にしない（期限が来たことを、その時刻に知らせる）。
- **書き込みの試し直し**：トークンを得た後の書き込みが DB の一時的な失敗で止まると、数回（合わせて 6 秒ほど）試し直す。使った refresh token と device code は、二度は通らないためである。
  ただし、試し直しは借用の終わりの 5 秒前までに限る。
  一回ごとの書き込み（プールの接続を待つ時間を含む）も、その時刻で打ち切る。
  借用が切れると、別の towa-api が同じ行を取りうるためである。
  時刻を過ぎたら書くのをあきらめ、答えは失われる（「答えを失うとき」）。
- **同時に動かす数**：一つの towa-api が同時に行う問い合わせは 8 まで。残りは次の周期に回し、借用も取らない。
  そのうち device flow の問い合わせは 4 までとし、各周期では更新を先に取る。
  応答の遅い途中のログインが多くても、更新が期限まで待たされないためである。
  取る順は、問い合わせの時刻（ログインは `next_ms`、更新は `refresh_ms`）の早い順で、待つ時間の長いものから取る。応答の遅いエンドポイントのログインが枠を回し続けても、ほかのログインが順番を飛ばされない。一回の問い合わせを問い合わせの間隔で打ち切ることはしない。device code の答えが失われると、その code は二度と使えないためである。
- **応答の大きさ**：エンドポイントの応答の本文は 64 KiB まで読み、超えたら読むのをやめて一時的な失敗とする（`Content-Length` で超えるとわかれば、読み始めない）。
- **`verification_uri`**：利用者が開いて `user_code` を入れる場所なので、`https` に限る（試験の偽の GitHub のため、ループバックの宛先だけは `http` も受ける）。ほかは、ログインを始めるときの失敗（`502`）にする。
- **借用の確かめ**：問い合わせの直前に、借用をまだ持っているかを確かめて延ばす。持っていなければ問い合わせない。借用を取るときは、行がまだ問い合わせの時刻に来ていることも条件にする（別の towa-api が終えた直後の行を、すぐに問い合わせない）。
- **止めるとき**：towa-api が止まるときは、新しく借用を取らず、問い合わせ中のものが書き終わるのを待つ（問い合わせの時間と 10 秒まで）。
- **refresh token のないトークン**：期限はあるが refresh token がないときは、期限の時刻にログインを `expired` にし、`credential.login_expired` を出す。
- **定まった断り**：更新の応答の OAuth の誤り（`error`）は、`temporarily_unavailable` と `slow_down` を除いて、すべて refresh token が使えないことを表すとみなす。応答がない、`429`、`5xx`、OAuth の応答として読めない本文は、一時的な失敗とし、ログインを終わらせない。GitHub は誤りを `200` で返すので、状態コードでは分けない。
- **device flow の問い合わせの失敗**：応答がない、`5xx` は、間隔を空けて問い合わせ直し、コードの期限まで続ける。`authorization_pending`、`slow_down`、`access_denied`、`expired_token`、`temporarily_unavailable` のほかの誤りは、ログインを `failed` にする。
- **ログインを始めるときの失敗**：device authorization のエンドポイントが断るか応答しないと、`502`（`UPSTREAM_FAILED`）で答え、ログインを作らない。
- **共有のログインを断る形**：Project を読める人（member など）で admin でない人には `403`、Project を読めない人には `404` で答える。
- **ログインし直しの条件**：Credential は、towa-broker のもので、同じ OAuth App のログインで作ったもの（`credential_logins` の行がある）に限る。API で値を送って作った Credential は、ログインでは差し替えない（`400`）。`project` と一緒には渡せない（Credential の Project が残る）。
- **OAuth App の変更**：ログインが使っている（途中のログインか、Credential のログインがある）OAuth App は、消せず、slot と field も変えられない（`409`）。Credential は作ったときの slot を持つためである。client ID とエンドポイントは変えられる。登録と削除は、イベント `oauth_app.changed`、`oauth_app.deleted`（Project を持たない）にする。
- **完了の時点の確かめ**：完了のトランザクションは、OAuth App の行を最初に押さえ、その slot と field を使う（OAuth App の変更と削除は、同じ行を押さえてから使われているかを確かめるので、行き違わない）。新しい Credential を作るときに、OAuth App の slot が egress の ruleset に残っていて、field がその slot の `fields` にある（`fields` のない slot なら field がない）かを確かめ直す。なければ、ログインを `failed` にする。ログインし直しでは、Credential が取り消されていないこと、slot が同じことを確かめ直す。
  あわせて、ログインを始めた人について次を確かめ直す。
  権限の元とトークンの持ち主の principal が無効にされていないこと。
  Project の共有の Credential になる（か、それを差し替える）ときは、その Project がまだあり、権限の元がその admin であること（運用者は、すべての Project で admin とみなす）。
  ログインし直しでは、権限の元がまだ Credential の持ち主か運用者であること。
  どれかが成り立たなければ、ログインを `failed` にし、理由を `error` に書く（Credential は作らず、値も差し替えない）。
  これらは読むだけで、principal と member の行は押さえない。
  確かめる相手は principal で、トークンが取り消されたかどうかは見ない。
  GitHub が出したトークンは捨てるだけで、GitHub に取り消しは送らない。
- **user_code の置き場所**：`user_code` と `verification_uri` は、ログインの行に置き、`pending` のあいだだけ `GET /v1/logins/{id}` に載せる。
  ログインが終わると（`completed`、`denied`、`expired`、`failed`）、`device_code` と一緒に消す（列は `NOT NULL` なので空文字列にする）。
  ただし、冪等キーの記録には、最初の応答として残る（記録の期限まで）。
  イベントには載せない。
- **Credential の応答**：`GET /v1/credentials`（と一件）は、ログインで作った Credential に `login`（OAuth App、`active` か `expired`、アクセストークンの期限、最後の誤り）を載せる。

## 差し替えが kanata に届くまで

更新とログインし直しは、Credential の値を差し替えるだけで、egress の設定は変えない（egress の版は上げない）。
kanata は、値を towa-broker の答えの `ttl` のあいだキャッシュし、その後に問い合わせ直して新しい値を得る。

- `ttl` は、towa-broker の `ttl_secs`（既定 60 秒）と、アクセストークンの期限までの時間の短いほうにする。期限を過ぎた値は返さない。
- 更新は期限の 10 分前に行うので、期限の 60 秒前より後にキャッシュしない kanata の約束と合わせて、kanata が期限の過ぎた値を使うことはない。
- 更新の直後の `ttl` のあいだは、古いアクセストークンが使われうる。GitHub が更新のときに古いアクセストークンを無効にするなら、そのあいだの要求は `401` になりうる。
- 新しい Credential を作るときだけ、egress の版を上げる。値を API で送って作るときと同じく、それを指す ruleset を消す書き込みと順番を待つためである。

## 試験

`crates/towa-api/tests/logins.rs` は、偽の GitHub（device flow、`slow_down`、拒否、期限切れ、refresh token を替える更新、更新を断るものと答えないもの）を相手に、`docs/features/logins.feature` のシナリオのうちマシンを動かさずに確かめられるものを、SQLite と PostgreSQL の両方で確かめる。
値と期限は `broker::resolve` で読む。
同じ DB に二つ目の常駐の処理を動かし、同じ refresh token で二度更新しないこと（二度更新すると、ログインが `expired` になる）も確かめる。
応答の遅い途中のログインを 15 つ置いても、device flow の問い合わせが同時に 4 を超えず、更新が続くことと、途中のログインの上限も確かめる。
完了の時点の確かめ（admin でなくなった人、無効にされた人、運用者）も確かめる。
更新の失敗が期限を過ぎて続いてもログインが `active` のままで、`credential.login_refresh_failing` が一度だけ出て、相手が答えるようになると値が戻り `credential.login_recovered` が一度だけ出ること（二つ目の常駐の処理を動かしたまま）と、そのあいだの定まった断りでは `expired` になることも確かめる。
`crates/towa-broker/tests/transport.rs` は、`expires_at` と、期限で縮めた `ttl` が kanata への答えに載ることを確かめる。
sagit の `scripts/e2e/2c.sh` は、偽の GitHub に向けた OAuth App で `towa credential login` を行い、マシンの中から本物のトークンを持たずに上流に送り、更新の後に新しいトークンが届くことを確かめる。
ただし、トークンの寿命（30 秒）は kanata の期限の余裕（60 秒）より短いので、kanata は値をキャッシュしない。期限で縮めた `ttl` は、`crates/towa-broker/tests/transport.rs` だけが確かめる。

## 作らないもの

- client secret を要するログイン（web application flow）。
- マシンの中でのログイン。towa の外の broker が受け持つ（[外の broker への約束と API](broker-api.md)）。
- GitHub 以外の device flow の相手。形は一般の device flow（RFC 8628）に合わせるが、確かめるのは GitHub だけである。
- refresh token の取り消し（GitHub への revoke）。Credential を取り消すと、towa の持つ値を消すだけである。
