# Webhook（段階 2e）

上位層は、イベントを購読し続けなくても、Project のイベントを HTTP で受け取れる。
承認の流れ（[egress の設計](egress.md#承認の流れ段階-2d)）で、拒否を承認者に届ける入口になる。

## 資源

| 操作 | パス | 権限 |
| --- | --- | --- |
| 作る、一覧 | `POST`、`GET /v1/projects/{project}/webhooks` | Project の admin（`projects:admin`） |
| 読む、変える、消す | `GET`、`PATCH`、`DELETE /v1/webhooks/{id}` | 同じ |

- **本文**：`url`（http か https）、`kinds`（イベントの種類か、`*` で終わる前置き。省くとすべて）、`description`。`PATCH` では、これらと `enabled` を変えられる。
- **始まり**：作った時点より後のイベントから送る。過去のイベントは送らない（要るなら `GET /v1/events` で読む）。
- **秘密**：署名の鍵（`whsec_` で始まる）は、作ったときの応答にだけ載る。同じ冪等キーで送り直したときの応答と、読むときの応答には載らない。towa-api に towa-broker の鍵（`[broker]`）があれば、それで封じて DB に置く。なければ、そのまま置く。
- **マシンのトークン**：呼べない（`403`）。
- **イベント**：`webhook.created`、`webhook.changed`、`webhook.deleted`、`webhook.disabled`。

## 送り方

- **形**：イベント一つにつき一つの `POST`。本文は `{"type": <種類>, "data": <イベント>}` で、`data` は `GET /v1/events` の一件と同じである。
- **署名**：[Standard Webhooks](https://www.standardwebhooks.com/) のとおり、`webhook-id`、`webhook-timestamp`、`webhook-signature`（`v1,<HMAC-SHA256>`）のヘッダーを付ける。`webhook-id` はイベントの番号から作る（`evt_<seq>`）ので、同じイベントを送り直すときも変わらない。受け手は、これで二度目を捨てられる。時刻と署名は、送るたびに作り直す。
- **順序と再試行**：Webhook ごとに、イベントの番号の順に一件ずつ送る。`2xx` の応答で次へ進み、それ以外の応答か、応答がないときは、同じイベントを、間隔を倍にしながら（上限 `max_backoff_secs`、既定 5 分）送り直す。届くまで後のイベントは送らないので、受け手は順に受け取る。少なくとも一度は届くが、二度届くことはある。
- **止まるとき**：失敗が `disable_after_secs`（既定 3 日）続くと、`enabled` を偽にし、`webhook.disabled` を出す。`PATCH` で `enabled: true` にすると、止まった所から送り直す。
- **時間**：一回の送信は `timeout_secs`（既定 10 秒）まで。リダイレクトはたどらず、プロキシは使わない。
- **複数の towa-api**：Webhook ごとに、送っている towa-api が 60 秒の借用（`lease_until_ms`）を持つ。ほかの towa-api は、借用が切れるまで同じ Webhook を送らない。

## 宛先の制限

Project の admin が、towa-api からしか届かない宛先（クラウドのメタデータのアドレスや、内部のサービス）へ、towa-api に送らせることを防ぐ。

- 既定では、ループバック、プライベート、リンクローカル、共有アドレス（100.64.0.0/10）、IPv6 のユニークローカルなどの宛先を断る。登録のときに IP アドレスの URL を断り、送るたびに名前を引いた結果からも外す（登録の後で名前が内部を指すように変わっても届かない）。
- 運用者は、towa-api の設定の `[webhooks]` の `allow_private = true` で、これを許せる。上位層が同じ内部のネットワークにいる構成のためである。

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
