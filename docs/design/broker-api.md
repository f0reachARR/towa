# 外の broker への約束と API（段階 2h）

マシンの中での OAuth のログイン（Claude Code の PKCE など）は、towa の外の broker が受け持つ。
towa は、その broker が頼ってよい約束と、broker が呼ぶ gRPC の API を用意する。

## 外に置く理由

マシンの中でのログインで broker が行うのは、次のことである。

- トークンのエンドポイントへの要求を読み、知らない要求を断る。
- 本物のトークンを保存し、プレースホルダーと入れ替える。
- 期限が近づいたら `401` を返して、クライアントに更新させる。

どれも OAuth と相手ごとのくせの話で、マシンを貸すという towa の役割とは関係がない。
kanata の broker の取り決め（kanata の `docs/design/broker-v2.md`）に従う部品なので、kanata を towa なしで使う場合にも使える。
そこで、別のリポジトリに置く。

towa の役割は、どのマシンに、どの secret source の、どの `ref` を割り当てるかを決め、kanata の設定に組み立てることである。
これは段階 1e からある（運用者が secret source と `ref` で登録する Credential を、マシンに結びつける）。
足すのは、broker がログインを忘れるべき時を知る手段と、割り当てを確かめ直す手段だけである。

## ログインの単位

マシンの中でのログインは、`ref` とクライアント名（マシンの ID）の組ごとに持つ。

- そのマシンの中で行ったログインなので、ほかのマシンや、ほかの人の値は混ざらない。
- 誰がログインできるかは、そのマシンを操作できる人で決まる（[マシンを操作できる人](sharing.md)）。broker は、誰がログインしたかを知らなくてよい。
- 一つのログインを複数のマシンで共有しない。kanata は、交換の直列化とキャッシュの破棄を、`ref` とクライアントの組ごとに行う。二台が同時に更新すると、替わる refresh token を取り合って片方が失敗するためである。

## towa が約束すること

外の broker は、次のことを前提にしてよい。

- **割り当て**：kanata が broker に `ref` とクライアントで問い合わせるのは、towa がそのマシンにその Credential を割り当てたときだけである。towa は、結びつけの決まり（ADR 5）と、個人と共有の決まり（段階 2f）を満たす Credential だけを割り当てる。
- **クライアント名**：マシンの ID である。towa は、一度使った ID を別のマシンに使わない。
- **マシンを消したとき**：kanata がクライアントを消し、プレースホルダーが替わる。broker が kanata の取り決めどおりにプレースホルダーを照らし合わせていれば、合図を受け取り損ねても、古いログインは使われない。
- **合図**：取り消し、結びつけが外れたこと、マシンの削除を、下の `Watch` で順に流す。

broker に求めること：

- ログインを `ref` とクライアントの組ごとに持ち、kanata の取り決めどおりプレースホルダーと一緒に保存し、照らし合わせる。
- `Watch` の合図を受けたら、該当するログインを忘れる。
- 値を返す前に、`Check` で割り当てを確かめ直してよい（推奨。短くキャッシュしてよい）。

## API

towa-api が、broker 向けの gRPC のサービスを提供する（`proto/towa/source/v1/source.proto`、パッケージ `towa.source.v1`、サービス `Source`）。
上位層向けの HTTP の API とは別の待ち受けである。

```proto
service Source {
  // The changes that make the broker forget logins, from `cursor` on, then as they happen.
  rpc Watch(WatchRequest) returns (stream Change);
  // Whether `ref` is assigned to the client now, and why not.
  rpc Check(CheckRequest) returns (CheckResponse);
}

message WatchRequest {
  // The last change seen; 0 for the first. Absent: from now on.
  optional uint64 cursor = 1;
}

message Change {
  uint64 cursor = 1;
  oneof change {
    // Forget every login of the ref.
    Revoked revoked = 2;
    // Forget the login of the ref for this client.
    Unbound unbound = 3;
    // Forget every login for this client.
    ClientGone client_gone = 4;
  }
}

message Revoked { string ref = 1; }
message Unbound { string ref = 1; string client = 2; }
message ClientGone { string client = 1; }

message CheckRequest { string ref = 1; string client = 2; }
message CheckResponse {
  bool assigned = 1;
  // Why not, when not (the same reasons as towa-broker's).
  string reason = 2;
}
```

### Watch

- **流すもの**：その broker の secret source の `ref` に関わる変更だけである。
  - `Revoked`：Credential の取り消し。
  - `Unbound`：マシンの egress の欄の変更や取り消しで、結びつけが外れたこと。
  - `ClientGone`：その source の `ref` を結びつけていたマシンの削除。
- **元**：towa のイベントの表から選び、型に直して流す。カーソルはイベントの番号である。新しい変更のログは持たない。
- **順序と届き方**：番号の順に流し、少なくとも一度は届く。broker は、最後に処理したカーソルを覚え、つなぎ直したときにそこから読む。同じ変更が二度届いてもよいように扱う。
- **結びつけが外れたことの記録**：今の `machine.egress_changed` は新しい欄だけを持つ。外れた Credential を `Watch` で流せるよう、イベントに外れた Credential（`unbound`）を足す。
- **つながりの保ち方**：変更がないあいだも、一定の間隔で空の知らせを送る（gRPC の keepalive でもよい）。

### Check

- 今の towa-broker が `Resolve` のたびに行う確かめと同じことを、値を返さずに行う。Credential がその source のもので、取り消されておらず、そのマシンの欄のその slot に今結びつき、組み立てと同じ条件で使えるか（持ち主が無効でない、個人のものなら持ち主が Project にいて、マシンの木が共有されていない）。
- 答えは、使えるかどうかと理由だけである。値も、マシンや持ち主の詳しいことも返さない。

### 待ち受けと認証

- **待ち受け**：towa-api の設定の `[source_api]` に、`listen`（`tcp:HOST:PORT`）、`cert`、`key`、`client_ca` を書く。クライアント証明書なしでは待ち受けない。
- **どの broker か**：運用者が、secret source ごとに、その broker のクライアント証明書の名前（SAN の DNS 名）を登録する（`PUT /v1/source-clients/{source}`、本文 `{"names": [...]}`）。secret source の資源は kanata の設定そのものなので、そこには入れない。
- **見える範囲**：towa は、証明書の名前から secret source を引き、その source の `ref` についてだけ答え、流す。ほかの source の Credential も、towa のほかのイベントも見えない。登録のない証明書は断る（`PERMISSION_DENIED`）。
- **towa-broker との関係**：towa-broker は towa の DB を直接読むので、この API を使わない。

## 作らないもの

- **broker から towa への書き込み**：ログインした、更新に失敗した、といったことは、broker が自分で上位層に出す。towa のイベントに取り込む口は作らない。必要になったら、Credential ごとの状態を報告する狭い API を考える。
- **`ref` の持ち主の仕組み**：マシンの外でのログイン（段階 2g の形）を外の broker に移すには、どの `ref` に誰がログインしてよいかを broker が知る手段が要る。broker が利用者の委任で Credential を作る口（`Claim`）か、持ち主を引く口（`Owner`）を、移すときに足す。
- **OAuth の broker そのもの**：別のリポジトリで作る。towa のこの段階では作らない。
- **運用者全体の Webhook**：broker は `Watch` を使うので要らない。
