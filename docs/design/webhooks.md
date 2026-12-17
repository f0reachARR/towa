# Webhook（段階 2e）

上位層は、イベントを購読し続けなくても、Project のイベントを HTTP で受け取れる。
承認の流れ（[egress の設計](egress.md#承認の流れ段階-2d)）で、拒否を承認者に届ける入口になる。

## 資源

| 操作 | パス | 権限 |
| --- | --- | --- |
| 作る、一覧 | `POST`、`GET /v1/projects/{project}/webhooks` | Project の admin（`projects:admin`）。作ると変えるには、イベントを読む権限（`machines:read`）も要る（Webhook は、イベントを読むのと同じものを届けるため） |
| 読む、変える、消す | `GET`、`PATCH`、`DELETE /v1/webhooks/{id}` | 同じ |

- **本文**：`url`（http か https）、`kinds`（イベントの種類か、`*` で終わる前置き。省くとすべて）、`description`。`PATCH` では、これらと `enabled` を変えられる。
- **始まり**：作った時点より後のイベントから送る。過去のイベントは送らない（要るなら `GET /v1/events` で読む）。
- **秘密**：署名の鍵（`whsec_` で始まる）は、作ったときの応答にだけ載る。同じ冪等キーで送り直したときの応答と、読むときの応答には載らない。towa-api に towa-broker の鍵（`[broker]`）があれば、それで封じて DB に置く。なければ、そのまま置く。
- **数**：Webhook は Project ごとに 20 まで（超えると `409`）。同時に作っても、Project の行を押さえて一つずつ数える。
- **マシンのトークン**：呼べない（`403`）。
- **イベント**：`webhook.created`、`webhook.changed`、`webhook.deleted`、`webhook.disabled`。URL はホスト名だけを載せ、誤りの文からも URL を除く。チャットの Webhook のように URL そのものが鍵になることがあり、イベントは Project の viewer も読むためである。
- **持ち主**：Webhook は Project のもので、作った人のものではない。作った人が admin でなくなっても、Project から抜けても、送り続ける。

## 送り方

- **形**：イベント一つにつき一つの `POST`。本文は `{"type": <種類>, "data": <イベント>}` で、`data` は `GET /v1/events` の一件と同じである。
- **署名**：[Standard Webhooks](https://www.standardwebhooks.com/) のとおり、`webhook-id`、`webhook-timestamp`、`webhook-signature`（`v1,<HMAC-SHA256>`）のヘッダーを付ける。`webhook-id` はイベントの番号から作る（`evt_<seq>`）ので、同じイベントを送り直すときも変わらない。受け手は、これで二度目を捨てられる。時刻と署名は、送るたびに作り直す。
- **順序と再試行**：Webhook ごとに、イベントの番号の順に一件ずつ送る。`2xx` の応答で次へ進み、それ以外の応答か、応答がないときは、同じイベントを、間隔を倍にしながら（上限 `max_backoff_secs`、既定 5 分）送り直す。届くまで後のイベントは送らないので、受け手は順に受け取る。少なくとも一度は届くが、二度届くことはある。
- **止まるとき**：失敗が `disable_after_secs`（既定 3 日）続くと、`enabled` を偽にし、`webhook.disabled` を出す。`PATCH` で `enabled: true` にすると、止まった所から送り直す。止まっているあいだも、保持期間（[API](api.md#保持)）はその Webhook がまだ受け取っていないイベントを消さない。
- **時間**：一回の送信は `timeout_secs`（既定 10 秒、上限 25 秒）まで。リダイレクトはたどらず、プロキシは使わない。
- **複数の towa-api**：Webhook を送る一回の実行ごとに、60 秒の借用（`lease_until_ms` と `lease_owner`）を持ち、一件届けるたびに延ばす。ほかの実行は、借用が切れるまで同じ Webhook を送らない。カーソルを進めること、失敗を記録すること、借用を返すことは、借用を持つ実行だけができる。
- **同時に送る数**：一つの towa-api が同時に送る Webhook は 16 まで。残りは次の周期に回し、借用も取らない。送る順は、次に送れる時刻（`next_ms`）の早い順で、待つ時間の長いものから送る。届けるたびに `next_ms` をその時刻にするので、送ったばかりの Webhook は待っているものの後ろに回る。
- **受け取らない種類**：`kinds` に合わないイベントは送らずにカーソルを進める。その書き込みは、次に届けた一件と一緒にするか、一ページ（100 件）の終わりに一度だけする。
- **途中の変更**：止める、消す、URL や種類を変えると、実行中の送信は、次の一件の前に止まる（送っている最中の一件は届くことがある）。
- **towa-api の側の誤り**：秘密を開けないとき（towa-broker の鍵を外したときなど）も、送信の失敗と同じく間隔を空けて試し直し、続けば止める。誤りは `last_error` で見える。

## 宛先の制限

Project の admin が、towa-api からしか届かない宛先（クラウドのメタデータのアドレスや、内部のサービス）へ、towa-api に送らせることを防ぐ。

- 既定では、ループバック、プライベート、リンクローカル、共有アドレス（100.64.0.0/10）、IPv6 のユニークローカルなどの宛先を断る。登録のときに IP アドレスの URL を断り、送るたびに名前を引いた結果からも外す（登録の後で名前が内部を指すように変わっても届かない）。
- 断る宛先には、IPv6 の中の IPv4（`::ffff:a.b.c.d`、`::a.b.c.d`、NAT64 の `64:ff9b::/96`、6to4 の `2002::/16`）が内部を指すものも含む。
- 運用者は、towa-api の設定の `[webhooks]` の `allow_private = true` で、これを許せる。上位層が同じ内部のネットワークにいる構成のためである。後で許さなくした場合、許していたあいだに登録した内部の宛先には、送るときに断る。

## 設定

```toml
[webhooks]
allow_private = false      # 内部の宛先を許すか
disable_after_secs = 259200
timeout_secs = 10
max_backoff_secs = 300
```

## 試験

`crates/towa-api/tests/webhooks.rs`（署名、順序、種類の絞り込み、再試行と同じ `webhook-id`、止まって戻ること、秘密が一度だけ見えること、admin でない member が触れないこと）と、`webhooks.rs` の単体試験（Standard Webhooks の参照の例との一致、宛先の判定）。sagit の `scripts/e2e/2c.sh` では、上位層の受け手が、拒否と、許可が効いたことを Webhook で受け取る。

## 段階 2e で作っていないもの

- 署名の鍵の入れ替え。今は、消して作り直す。
- 運用者の、Project に属さないイベント（ノード、Principal）の Webhook。
- 送った記録（いつ、どの応答だったか）の一覧。今は、最後の誤りと試行の回数だけを持つ。
- 非対称の署名（Standard Webhooks の `v1a`）。
