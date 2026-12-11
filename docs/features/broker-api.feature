# language: ja
# 段階 2h：外の broker への約束と API。broker は secret source ごとに登録した証明書でつなぎ、
# 自分の source の ref に関わる変更だけを Watch で受け取り、Check で割り当てを確かめる
# （docs/design/broker-api.md）。

機能: 外の broker が、ログインを忘れるべき時を知る
  マシンの中でのログインを預かる外の broker として
  取り消しや削除で使えなくなったログインを、確実に忘れたい

  背景:
    前提 運用者が secret source "oauth" を外の broker に向けて登録している
    かつ 運用者が "oauth" の broker の証明書の名前 "oauth-broker.internal" を登録している
    かつ "oauth" の ref を持つ Credential "claude-team" が、マシン "m-1" と "m-2" に結びついている

  シナリオ: 取り消しを受け取る
    前提 broker が Watch でつないでいる
    もし "claude-team" が取り消される
    ならば broker は "claude-team" の Revoked を受け取る

  シナリオ: 結びつけが外れたことを受け取る
    前提 broker が Watch でつないでいる
    もし "m-1" の egress の欄から "claude-team" が外される
    ならば broker は "claude-team" と "m-1" の Unbound を受け取る
    かつ "m-2" については何も受け取らない

  シナリオ: マシンの削除を受け取る
    前提 broker が Watch でつないでいる
    もし "m-2" が消される
    ならば broker は "m-2" の ClientGone を受け取る

  シナリオ: つなぎ直したら、続きから受け取る
    前提 broker が カーソル 41 まで処理して切れた
    かつ 切れているあいだに "m-1" が消された
    もし broker がカーソル 41 を渡してつなぎ直す
    ならば broker は "m-1" の ClientGone を受け取る

  シナリオ: ほかの source の変更は見えない
    前提 broker が Watch でつないでいる
    もし towa-broker の source の Credential が取り消される
    ならば broker は何も受け取らない

  シナリオ: 登録のない証明書は断られる
    もし 登録のない名前の証明書で Watch を呼ぶ
    ならば PERMISSION_DENIED で断られる

  シナリオアウトライン: 割り当てを確かめる
    もし broker が "claude-team" と <マシン> で Check を呼ぶ
    ならば assigned は <結果> で、理由は <理由> である

    例:
      | マシン                       | 結果 | 理由                 |
      | "m-1"                        | 真   | なし                 |
      | 結びつけていないマシン       | 偽   | 結びついていない     |
      | 消されて忘れられたマシン     | 偽   | マシンがない         |

  シナリオ: ほかの source の ref は確かめられない
    もし broker が towa-broker の source の ref で Check を呼ぶ
    ならば その ref はないものとして答えられる
