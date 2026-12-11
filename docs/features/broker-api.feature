# language: ja
# 段階 2h：外の broker への約束と API。broker は問い合わせのたびに Check で割り当てと binding を
# 確かめ、List と Watch で割り当ての変化を知る（docs/design/broker-api.md）。

機能: 外の broker が、マシンの中のログインを使ってよいかを知る
  マシンの中でのログインを預かる外の broker として
  使えなくなったログインを、決して使わないようにしたい

  背景:
    前提 運用者が secret source "oauth" を外の broker に向けて登録している
    かつ 運用者が "oauth" を名乗れる証明書の名前 "oauth-broker.internal" を登録している
    かつ Project "team" に、source "oauth"、ref "claude" の共有の Credential "claude-team" がある
    かつ alice の個人のマシン "m-1" の slot "claude.session" に "claude-team" が結びついている

  シナリオ: 結びついていれば、binding と一緒に使えると答える
    もし broker が source "oauth"、ref "claude"、クライアント "m-1" で Check を呼ぶ
    ならば 状態は ASSIGNED で、binding が返る

  シナリオ: 同じ ref の別の Credential に付け替えると、binding が変わる
    前提 broker が "m-1" の binding を覚えている
    かつ Project "team" に、同じ ref "claude" の Credential "claude-team-2" がある
    もし alice が "m-1" の "claude.session" を "claude-team-2" に付け替える
    ならば Check の状態は ASSIGNED だが、binding は前と違う

  シナリオ: 個人のマシンを共有に変えると、binding が変わる
    前提 broker が "m-1" の binding を覚えている
    もし alice が "m-1" の shared_with を [bob] にする
    ならば Check の binding は前と違う

  シナリオ: 共有の一覧の人を入れ替えても、binding が変わる
    前提 "m-1" の shared_with が [bob] で、broker が "m-1" の binding を覚えている
    もし alice が "m-1" の shared_with を <一覧> にする
    ならば Check の binding は前と違い、List の binding も同じ値になる

    例:
      | 一覧        |
      | [carol]     |
      | ["project"] |

  シナリオ: 付け替えて元に戻すと、元の binding に戻る
    前提 broker が "m-1" の binding を覚えている
    もし alice が "m-1" の "claude.session" を "claude-team-2" に付け替え、また "claude-team" に戻す
    ならば Check の binding は最初と同じになる（同じ割り当てのログインは、また使える）

  シナリオ: 取り消し、結びつけが外れたこと、マシンの削除
    もし <変更> が起きる
    ならば Check の状態は NOT_ASSIGNED になる

    例:
      | 変更                                 |
      | "claude-team" の取り消し             |
      | "m-1" の egress の欄から外すこと     |
      | "m-1" の削除と、ノードからの忘却     |

  シナリオ: 個人の Credential の持ち主が抜けると、止まる
    前提 "m-1" の slot に、alice の個人の Credential "claude-alice"（source "oauth"、ref "claude-me"）が結びついている
    もし alice が Project "team" から抜ける
    ならば ref "claude-me" の Check の状態は PAUSED になる
    もし alice が Project "team" に戻る
    ならば 状態は ASSIGNED に戻る

  シナリオ: 割り当ての変化を、版の知らせで取りこぼさない
    前提 broker が "oauth" の Watch でつなぎ、List で版と割り当てを読んだ
    もし alice が Project から抜ける（イベントの出ない変更）
    ならば broker は新しい版を受け取る
    かつ List し直すと、"claude-alice" の割り当ての状態が PAUSED になっている

  シナリオ: 忘れられたマシンは List に出ない
    もし "m-1" が消され、ノードから忘れられる
    ならば "oauth" の List に "m-1" は出ない

  シナリオ: ほかの source は名乗れない
    もし "oauth-broker.internal" の証明書で、source "towa-broker" の Check を呼ぶ
    ならば PERMISSION_DENIED で断られる

  シナリオ: 名乗れる source でも、ほかの source の Credential は見ない
    前提 source "other" にも ref "claude" の Credential があり、"m-2" に結びついている
    もし broker が source "oauth"、ref "claude"、クライアント "m-2" で Check を呼ぶ
    ならば 状態は NOT_ASSIGNED である

  シナリオ: 登録のない証明書は断られる
    もし 登録のない名前の証明書で List を呼ぶ
    ならば PERMISSION_DENIED で断られる

  シナリオ: 登録を変えると、開いている Watch が閉じる
    前提 broker が "oauth" の Watch でつないでいる
    もし 運用者が "oauth" の名前の登録から "oauth-broker.internal" を外す
    ならば その Watch は閉じられ、つなぎ直すと PERMISSION_DENIED で断られる

  シナリオ: 一つのマシンに同じ source と ref は一つだけ
    もし alice が "m-1" の別の slot にも ref "claude" の Credential を結びつけようとする
    ならば 400 で断られる

  シナリオ: env の source の値は、二つの slot に入れてよい
    前提 型が env の secret source "plain" に、同じ ref の Credential が二つある
    もし alice が一つのマシンの二つの slot にその二つを結びつける
    ならば マシンは作られる

  シナリオ: 登録のある secret source は、型を変えられない
    もし 運用者が secret source "oauth" の型を env に変えようとする
    ならば 409 で断られる
