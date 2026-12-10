# towa-mcp（段階 2b）

towa-mcp は、AI のエージェントが towa のマシンを使うための MCP のサーバーである。
towa-api の REST とノードのデータプレーンを、MCP のツールに変換する（[計画](../plan.md)の段階 2b）。

## 権限を持たない変換にする

towa-mcp は、自分の権限も状態も持たない。
MCP のクライアントが要求ごとに送る `Authorization: Bearer` のトークンを、そのまま towa-api に渡し、データプレーンのトークンもそのトークンで取る。
呼び出し元にできることは、そのトークンでできることと同じである。

- トークンのない要求は、MCP の処理に入る前に `401` と `WWW-Authenticate: Bearer` で断る。トークンが有効かどうかは、towa-api が呼び出しのたびに確かめる。
- 上位層のサービスが利用者の代わりに使うときは、委任のトークン（権限の元が利用者、持ち主がサービス）を渡す。イベントには両方が残る。
- MCP のセッションは作らない（rmcp の stateless の形。応答は JSON で返す）。towa-mcp は要求のあいだに何も持たないうえ、セッションがあると、その ID を知った人が、直前のツールの答え（ファイルの中身や exec の出力）をトークンなしで読み直せてしまうためである。どの要求も、その要求のトークンだけで呼ぶ。
- マシンの中のエージェントが使うときのトークンは、kanata が注入する（段階 2c、[ADR 6](../adr/0006-machine-authority-and-broker.md)）。Streamable HTTP は HTTP と SSE なので、kanata の注入がそのまま効く。

## 形

- **通信路**：Streamable HTTP（rmcp）。`towa-mcp CONFIG.toml` で起動し、`/mcp` で待ち受ける。TLS はまだ持たないので、ループバックか、TLS を終える proxy の後ろに置く。
- **設定**：`listen`、`api_url`（towa-api の宛先）、`allowed_hosts`（受け付ける `Host`。既定はループバックの名前だけで、DNS rebinding を防ぐ。空にすると rmcp が何も確かめなくなるので、空は起動で断る）。`Origin` の付いた要求（ブラウザーからの要求）は断る。
- **時間の上限**：towa-api への呼び出しは 60 秒、ノードへの接続と呼び出しの最初の答えは 15 秒で打ち切る。応答しない towa-api やノードが、ツールを待ち時間より長く止めないようにするためである。
- **towa-api との関係**：towa-api の HTTP の API だけを使い、DB には触れない。作成と操作の要求には、ツールの呼び出しごとに新しい冪等キーを付ける。

## ツール

| ツール | 中身 |
| --- | --- |
| `list_projects`、`list_templates`、`list_images`、`list_machines`、`get_machine` | towa-api の一覧と詳細 |
| `create_machine` | Template からマシンを作る（名前と egress の欄は省ける） |
| `set_machine_state` | 望む状態を `running`、`stopped`、`suspended` にする |
| `delete_machine` | マシンを消す |
| `commit_machine` | stopped のマシンを Image にする（名前とタグを付けられる） |
| `exec` | コマンドを実行し、終了の状態と出力を返す |
| `exec_output` | 動き続けている exec の続きを読む |
| `read_file`、`write_file` | ファイルを読む、まるごと置き換えて書く |

towa-api が断った要求も、入力の誤りも、ツールのエラーとして返す。
モデルが読んで次の手を選べるようにするためである。
パスに使う ID と名前は、英数字と `.`、`_`、`-` だけ（`.` と `..` を除く）を受け付ける。URL の解析器は `\` を `/` と読み、タブや改行を落とすので、`/` を断るだけでは別の経路に届いてしまう。
towa-api が `401` を返しても、MCP の HTTP の応答は `401` にならない。トークンの期限切れをクライアントが HTTP で知る形は、まだない。

### exec

MCP のツールは一回の呼び出しで答えを返すので、端末のような対話はできない。
そこで exec は、終わるか待ち時間（既定 60 秒、最大 600 秒）が過ぎるまで出力を読み、その時点の結果を返す。

- コマンドは `command`（`sh -c` に渡す一行）か `argv` で渡す。`stdin` を渡すと、書いてから閉じる。
- 出力は、標準出力と標準エラーのそれぞれについて、末尾の `max_output_bytes`（既定 32 KiB、最大 1 MiB）だけを返す。ビルドのログのように、終わりのほうが要ることが多いためである。返さなかった量は `omitted` に、次に読む位置は `offset` に入れる。
- 待ち時間は、exec が始まって ID がわかってから数える。待ち時間が 0 でも、ID を失わない。
- 標準入力は、呼び出しを開いてから別のタスクで送るので、大きさに上限はない（要求の本文の上限 8 MiB を除く）。
- 読む途中でノードとの流れが切れたら、そこまでの出力と ID に `error` を添えて返す。
- 求めた位置の出力がマシンのバッファから消えていたら、その分も `omitted` に数える。
- 待ち時間のうちに終わらなければ、`running: true` と exec の ID、位置を返す。exec はマシンの中で動き続ける（データプレーンの exec は、接続が切れても続く）。`exec_output` に ID と位置を渡すと、そこから続きを読める。親のエージェントが子のマシンに長い作業を頼み、後から結果を読む使い方を想定している。

### ファイル

`read_file` は、UTF-8 として読めればそのまま、読めなければ base64 で返す。
`max_bytes`（既定 256 KiB、最大 4 MiB）を超える続きがあれば、`next_offset` を返す。
ページの終わりで UTF-8 の文字が切れるときは、その文字を次のページに回す。
`write_file` は `encoding` に `base64` を指定すると、バイト列を書ける。
書いたファイルは、`user` を省くと exec と同じ Image の既定のユーザーのもの、`mode` を省くと 0644 になる（ノードのデータプレーンの `WriteFile` の既定。2026-12-10 に root から替えた）。

## 試験

- `crates/towa-api/tests/mcp.rs`：試験用の towa-api と偽のノードの前に towa-mcp を置き、rmcp のクライアントから、マシンの作成、exec（終了の状態、標準入力、出力の末尾、待ち時間を超えた exec の続き）、ファイル、commit を通す。トークンのない要求の `401` と、別の Principal のトークンでは届かないことも確かめる。
- `scripts/e2e/2b.sh`（`TOWA_E2E=2b`）：sagit で、本物の towa-api、towa-node、towa-mcp を動かし、curl で MCP を話す。alice がサービスに委任したトークンで、Firecracker と gVisor のマシンを作り、exec とファイルと commit を行い、イベントに alice とサービスが残ることを確かめる。

## 段階 2b で作っていないもの

- PTY セッション。MCP の一回の呼び出しに合わないので、exec と `exec_output` で代える。
- ポートの転送。マシンの中のエージェントが子とポートでつなぐには、Image に入れた CLI を使う（ADR 6）。
- Lease、Volume、egress の許可などのツール。必要になったら足す。
- TLS。今は proxy の後ろに置く。
