# 外の broker への約束と API（段階 2h）

マシンの中での OAuth のログイン（Claude Code の PKCE など）は、towa の外の broker が受け持つ。
towa は、その broker が頼ってよい約束と、broker が呼ぶ gRPC の API を用意する。

2026-12-22 に、マシンの外での GitHub のログイン（[段階 2g](logins.md)）も、外の broker に移すことを決めた（[ADR 6](../adr/0006-machine-authority-and-broker.md#改訂の記録)）。
下の設計はマシンの中でのログインだけを扱っている。
マシンごとではなく利用者ごとに持つログインに足りるかは、移すときに確かめる。

## 外に置く理由

マシンの中でのログインで broker が行うのは、次のことである。

- トークンのエンドポイントへの要求を読み、知らない要求を断る。
- 本物のトークンを保存し、プレースホルダーと入れ替える。
- 期限が近づいたら `401` を返して、クライアントに更新させる。

どれも OAuth と相手ごとのくせの話で、マシンを貸すという towa の役割とは関係がない。
kanata の broker の取り決め（kanata の `docs/design/broker-v2.md`）に従う部品なので、kanata を towa なしで使う場合にも使える。
そこで、別のリポジトリに置く。

towa の役割は、どのマシンに、どの Credential（secret source と `ref`）を割り当てるかを決め、kanata の設定に組み立てることである。
これは段階 1e からある。
足すのは、broker がその割り当てを確かめる手段と、割り当ての変化を知る手段である。

## ログインの単位と、割り当ての識別

マシンの中でのログインは、マシンごとに持つ。
一つのログインを複数のマシンで共有しない。
kanata は、交換の直列化とキャッシュの破棄を、`ref` とクライアントの組ごとに行う。
二台が同時に更新すると、替わる refresh token を取り合って片方が失敗するためである。

ただし、`ref` とクライアント名（マシンの ID）の組は、割り当ての識別にならない。
外の broker の `ref` は運用者が決める文字列で、相手のアプリごとに一つ（例：`claude`）にするのが自然である。
同じ `ref` を持つ Credential は、いくつもありうる。
`ref` とマシンの組で識別すると、次のことが起きる。

- **付け替え**：マシンの slot の Credential を、同じ `ref` の別の Credential に付け替えても、kanata のプレースホルダーは変わらない（slot とクライアントが同じため）。前の Credential のときのログインが、そのまま使われ続ける。
- **2f の穴**：alice の個人のマシンで、alice が自分の個人のアカウントでログインする。そのあと alice が bob を一覧に足すと、bob が alice のアカウントを使える。Project の共有の Credential は個人のマシンにも結びつけられ、共有を止めるのは個人の Credential だけだからである。

そこで、towa は割り当てごとに **binding**（不透明な値）を渡す。

- **作り方**：Credential の ID、マシンの ID、slot、マシンの木の共有の一覧から、towa の鍵による HMAC で作る。towa は binding を保存しない。鍵は towa-broker の鍵（`[broker]`）から導くので、鍵を替えると binding が変わり、ログインし直しになる。
- **変わるとき**：Credential が別のものに付け替わったとき、マシンの木の共有の一覧が変わったとき（個人から共有への変化だけでなく、一覧の人の入れ替え、たとえば bob から carol への変更や、`project` への変更も含む）。取り消しや結びつけが外れたときは、割り当てそのものがなくなる。
- **元に戻したとき**：slot の Credential を A から B に、また A に付け替えると、A のときの binding に戻る。一覧も同じで、前と同じ一覧に戻すと前の binding に戻る。binding は、その時点の割り当て（どの Credential を、どのマシンの、どの slot に、どの一覧の木で）だけから決まり、履歴を持たないためである。同じマシンの同じ Credential のログインがまた使えることは、意図したものである。そのログインは、同じ割り当てで行われたものだからである。
- **値の形**：HMAC-SHA256 の 32 バイト。鍵は towa-broker の最初の鍵からラベル `towa source binding v1` で導き、Credential の ID、マシンの ID、slot、木の共有の一覧（並べ替えて重なりを除き、項目ごとに長さを前に付けたもの。個人の木では空）を、長さを前に付けて並べる（[towa-api の設計](api.md#外の-broker-への-api段階-2h)）。`[broker]` のない towa-api は、この API を開かない。
- **broker の使い方**：ログインを保存するときに binding も一緒に保存し、値を返す前に今の binding と照らし合わせる。違えば、ログインしていないものとして扱う。kanata がプレースホルダーに求めるのと同じ形である。

これで、個人のマシンを共有に変えると、その木のログインはすべて終わる。
共有の一覧の人を入れ替えたときも同じで、前の一覧のときのログインは終わる。
共有のマシンで誰かが行ったログインは、一覧の人みなで使うことになる（[防がないこと](#防がないこと)）。

## towa が約束すること

外の broker は、次のことを前提にしてよい。

- **クライアント名**：マシンの ID である。towa は、一度使った ID を別のマシンに使わない。
- **一つのマシンに一つ**：towa は、一つのマシンの二つの slot に、同じ source と `ref` の Credential を結びつけることを断る。対象は型が `grpc` の secret source（broker が答えるもの）の Credential だけで、`env` や `file` の source の値は二つの slot に入れてよい。そのため、source、`ref`、クライアントの組で、割り当ては多くても一つである。この規則より前の行で二つ結びついているものと、`env` や `file` の source で二つ結びつけたあとに source の型を `grpc` に変えたものは、割り当てがないものとして答える（`NOT_ASSIGNED`、`List` に出さない）。
- **マシンを消したとき**：kanata がクライアントを消し、プレースホルダーが替わる。
- **suspend と restore**：クライアントとそのアドレスは、削除まで保たれる。ログインはそのまま使える。
- **ノードの移動や kanata の状態の作り直し**：プレースホルダーが替わるので、ログインし直しになる（安全側に倒れる）。

次のことは前提にできない。

- **kanata の設定がいつも最新であること**：towa が割り当てを外しても、ノードがその設定を受け取るまでのあいだ（ノードが止まっている、つながらないなど）、kanata は古い設定のまま broker に問い合わせる。持ち主の無効化や Project からの脱退のように、イベントを出さずに割り当てが止まる変更もある。そのため、broker は問い合わせのたびに towa に確かめる（下の `Check`）。towa-broker も、同じ理由で `Resolve` のたびに DB を確かめている。

broker に求めること：

- **MUST**：`Rewrite` の要求の段階と応答の段階のそれぞれの前に、`Check` で割り当てと binding を確かめる。
- **MUST**：`Resolve` で値を返す前にも `Check` で確かめる。答えは、towa-broker の `ttl_secs` と同じ程度（既定 60 秒）までキャッシュしてよい。
- **MUST**：`Check` に答えが得られないとき（towa-api に届かないなど）は、値を返さず、交換も通さない。ログインと更新は、towa-api が動いていることに依存する。
- **MUST**：ログインを、`ref`、クライアント、binding、kanata のプレースホルダーと一緒に保存し、どれかが違えば使わない。
- **SHOULD**：`List` と `Watch` で、なくなった割り当てのログインを消す。掃除のためで、消さなくても、上の確かめで使われることはない。

## API

towa-api が、broker 向けの gRPC のサービスを提供する（`proto/towa/source/v1alpha/source.proto`、パッケージ `towa.source.v1alpha`、サービス `Source`）。
外の broker のリポジトリが使い始めるまでは `v1alpha` とし、互換を保たずに変えてよいものとする。

```proto
service Source {
  // Whether a Credential of `source` with `ref` is assigned to the client now, and its binding.
  rpc Check(CheckRequest) returns (CheckResponse);
  // Every assignment of `source`, at an egress version.
  rpc List(ListRequest) returns (ListResponse);
  // The egress version, now and each time it changes (then List again).
  rpc Watch(WatchRequest) returns (stream Tick);
}

message CheckRequest {
  string source = 1;
  string ref = 2;
  // The kanata client's name: the machine's ID.
  string client = 3;
}

message CheckResponse {
  Status status = 1;
  // Only with STATUS_ASSIGNED.
  bytes binding = 2;
}

enum Status {
  STATUS_UNSPECIFIED = 0;
  // Assigned now: the value may be given, with this binding.
  STATUS_ASSIGNED = 1;
  // Not now, but may be again (the owner disabled, or out of the project): refuse, keep the login.
  STATUS_PAUSED = 2;
  // Not assigned (no Credential of this source and ref bound, revoked, unbound, the machine
  // gone): refuse and forget the login.
  STATUS_NOT_ASSIGNED = 3;
}

message ListRequest { string source = 1; }

message ListResponse {
  // towa's egress version this list was read at.
  uint64 version = 1;
  repeated Assignment assignments = 2;
}

message Assignment {
  string ref = 1;
  string client = 2;
  bytes binding = 3;
  // STATUS_ASSIGNED or STATUS_PAUSED.
  Status status = 4;
}

message WatchRequest { string source = 1; }

message Tick { uint64 version = 1; }
```

### Check

- **判定**：towa-broker の `Resolve` と同じ条件を、`ref` を Credential の ID ではなく source と `ref` として見る。そのマシンの欄のいずれかの slot に、その source と `ref` の Credential が今結びつき、組み立てと同じ条件で使えるか（取り消されていない、持ち主が無効でない、個人のものなら持ち主が Project にいて、マシンの木が共有されていない）。
- **答え**：状態と binding だけを返す。値も、Credential の ID も、持ち主も返さない。
- **ほかの source**：broker が名乗れない source を指すと `PERMISSION_DENIED` になる。名乗れる source の要求では、ほかの source の Credential は見ない。ほかの source に同じ `ref` があっても、それを漏らす答えはない。
- **状態の区別**：
  - `STATUS_PAUSED`：持ち主が無効になった、個人の Credential の持ち主が Project を抜けた。どちらも戻りうる。
  - `STATUS_NOT_ASSIGNED`：それ以外。broker はログインを忘れる。
  - 知らない状態の値を受け取った broker は、`STATUS_NOT_ASSIGNED` と同じに扱う。

### List と Watch

- **List**：その source の割り当てをすべて返す。元は、kanata の設定を組み立てるときと同じ計算で、egress の版と同じトランザクションで読む。忘れられたマシンの割り当ては含めない。
- **Watch**：つないだ時点の egress の版を送り、以後、版が変わるたびに送る。broker は版が変わったら `List` し直し、なくなった割り当てや binding の変わったログインを消す。towa-api は版を 1 秒ごとに読み、変わらなくても 30 秒ごとに今の版を送り直す（broker は、それより長く何も届かなければ、つなぎ直してよい）。
- **PAUSED の binding**：`List` は、止まっている割り当てにも、戻ったときと同じ binding を付ける。broker は、止まっているあいだもログインを消さずにおける。
- **イベントから作らない理由**：変更の種類ごとに合図を作ると、イベントを出さない変更（持ち主の無効化、Project からの脱退）、古いイベントの形、カーソルの扱い（DB を戻したときの巻き戻りなど）を、それぞれ扱う必要がある。egress の版は、kanata の設定を変えるすべての書き込みが最初に上げる。そのため、ノードのプロトコル（状態の取得と変化の購読）と同じ形で、取りこぼしなく扱える。
- **費用**：どの Project の egress の変更でも、全 broker が `List` し直す。大きさはその source の割り当ての数である。版の上がり方から、towa 全体の egress の書き込みの頻度が分かる。

### 待ち受けと認証

- **待ち受け**：towa-api の設定の `[source_api]` に、towa-broker と同じ形で `listen`（`unix:PATH` か `tcp:HOST:PORT`）と `[source_api.tls]`（`cert`、`key`、`client_ca`）を書く。TCP ではクライアント証明書を必須にする。Unix ソケットは 0600 で作り、同じホストの、同じ uid の broker だけが使う。
- **どの broker か**：運用者が、secret source ごとに、その broker のクライアント証明書の名前（SAN の DNS 名）を登録する（`PUT /v1/source-clients/{source}`、本文 `{"names": [...], "unix": false}`）。secret source の資源は kanata の設定そのものなので、そこには入れない。`unix` を真にすると、Unix ソケットでつないだ broker が、その source を名乗れる。
- **見える範囲**：要求の `source` を、証明書の名前（か Unix ソケット）で名乗れるかを、要求ごとに確かめる。名乗れなければ `PERMISSION_DENIED`。一つの名前を複数の source に登録してよい。
- **登録の変更**：登録を変えると（同じ内容で書き直しても、消しても）、その source の開いている `Watch` を `ABORTED` で閉じる（数秒以内）。broker はつなぎ直し、そのときに名乗れるかを確かめ直される。閉じるのは、登録が変わった、なくなったと読めたときだけで、towa-api が登録を一時的に読めないときは閉じずに、読めるまで読み直す。
- **登録できる source**：型が `grpc` の secret source で、towa-broker の source ではないもの。登録のある secret source は、消せず、型を `grpc` からほかに変えることもできない。
- **towa-broker との関係**：towa-broker は towa の DB を直接読むので、この API を使わない。判定は、towa-broker と同じ関数を使う（`ref` の引き方だけが違う）。

## 使い方の型

マシンの中でのログインに使う Credential は、相手のアプリごとに一つ、Project の共有の Credential として運用者が登録する（source は外の broker、`ref` はアプリの名前）。

- ログインはマシンごとなので、Credential を個人ごとに分ける必要はない。誰がログインできるかは、マシンの共有の一覧で決まる。
- 個人の Credential を使ってもよいが、得るものはない。
- `ref` を指定して Credential を登録できるのは、今までどおり運用者だけである。

## 防がないこと

- **共有のマシンでのログイン**：一覧の誰かが自分のアカウントでログインすると、一覧の人みなが、そのアカウントを使える。共有のマシンでは、共有のアカウントでログインする。
- **共有の木の commit から作った個人のマシン**：共有の木で一覧の人が仕込んだファイルは、commit で Image に残る。その Image から作った個人のマシンでログインすると、仕込まれたものがログインを使える。towa には、Image の中身を信頼できるかを判断する手段がない（[マシンを操作できる人](sharing.md#防がないこと)）。
- **公開クライアントの認可コード**：PKCE の公開クライアントでは、認可コードと verifier はマシンの中にある。マシンの中のプログラムがこれを外に持ち出せば、外でトークンを受け取れる。kanata の取り決めでも守れない範囲である。

## 作らないもの

- **broker から towa への書き込み**：ログインした、更新に失敗した、といったことは、broker が自分で上位層に出す。必要になったら、Credential ごとの状態を報告する狭い API を考える。
- **`ref` の持ち主の仕組み**：マシンの外でのログイン（段階 2g の形）を外の broker に移すには、どの `ref` に誰がログインしてよいかを broker が知る手段が要る。broker が利用者の委任で Credential を作る口（`Claim`）か、持ち主を引く口（`Owner`）を、移すときに足す。
- **OAuth の broker そのもの**：別のリポジトリで作る。towa は `Rewrite` を作らない（towa-broker は `UNIMPLEMENTED` のまま）。
- **ほかの形として考えたもの**：
  - towa-broker を外の broker の前に置き、問い合わせのたびに確かめる形。確かめは確実になるが、`Rewrite` の本文が towa-broker を通り、一段増える。
  - 今のイベントの SSE を、source に絞ったトークンで読ませる形。変更の種類ごとの合図を扱う必要が残る（上の「イベントから作らない理由」）。
