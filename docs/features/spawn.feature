# language: ja
# 段階 2c：マシンの中のエージェントが、自分のトークンで別のマシンを作る。

機能: マシンがマシンを作る
  利用者と対話する軽いエージェント（gVisor）として
  重いハーネス（Firecracker）を自分で作って作業を頼みたい
  ただし、自分に許された範囲を超えるマシンは作れないようにしたい

  背景:
    前提 alice が Project "dev" の member である
    かつ Template "light"（gVisor、egress あり）と "harness"（Firecracker）がある
    かつ alice が "light" から、方針 { classes: [firecracker], templates: [harness], max_children: 1 } つきのマシン "light-1" を作った

  シナリオ: マシンは自分の Principal として、利用者の権限で動く
    ならば "light-1" の中のプロセスはプレースホルダーだけを持ち、本物のトークンは持たない
    かつ towa-api から見ると、権限の元は alice、持ち主は "light-1" の Principal である
    かつ "light-1" の Principal は、ほかのトークンの持ち主にも Project のメンバーにもなれない

  シナリオ: 方針の中で子を作り、コマンドを実行する
    もし "light-1" の中のエージェントが towa-mcp で "harness" から子 "heavy" を作る
    ならば "heavy" は Firecracker で動き、親は "light-1"、egress の Principal は alice になる
    かつ イベントには、持ち主として "light-1" の Principal が残る
    もし エージェントが "heavy" で exec を呼ぶ
    ならば 結果が返る

  シナリオアウトライン: 方針と親の egress を超える子は作れない
    もし "light-1" の中のエージェントが <子> を作ろうとする
    ならば 403 で断られる

    例:
      | 子                                       |
      | "light"（方針にない Template）から          |
      | 2 台目（max_children を超える）             |
      | 親と違う egress の profile で               |
      | 親が持たない ruleset をつけて               |
      | 親が持たない Credential を結びつけて        |
      | 親自身のトークンを結びつけて                |
      | 方針の上限より大きく                        |
      | 方針つきで（親の depth が 1）               |

  シナリオアウトライン: 自分が作ったマシンにだけ届く
    もし "light-1" のトークンで <操作> を行う
    ならば <結果>

    例:
      | 操作                                | 結果                 |
      | 子 "heavy" を読む                    | 読める               |
      | 自分を読む                           | 読める               |
      | 自分を止める                         | 無いものとして 404   |
      | 兄弟（alice が作った別のマシン）に入る  | 無いものとして 404   |
      | マシンの一覧を読む                   | 子だけが返る         |
      | イベントを読む                       | 自分と子孫（孫を含む）のものだけが返る |
      | トークンや Credential を作る          | 403                  |
      | 子の egress を変える、子を commit する | 403                  |

  シナリオ: 親が眠っていても子は働き続ける
    前提 "light-1" が子 "heavy" に長い作業を頼んだ
    もし alice（上位層）が "light-1" を suspend する
    ならば "heavy" の作業は続く
    もし 作業が終わった後に "light-1" を戻す
    ならば "light-1" は exec_output で結果を読める
    # 待って親を戻すのは上位層の役目で、towa はエージェントを指揮しない。

  シナリオ: 親を消すと子孫も消え、トークンも使えなくなる
    前提 "light-1" に子 "heavy" がある
    もし alice が "light-1" を消す（DELETE でも、PATCH の desired_state: deleted でも）
    ならば "heavy" も消える
    かつ "light-1" のトークンは使えなくなる
    かつ alice が作った兄弟のマシンは残る
    # 要検討：commit の途中で消せない子は残り、方針を持てばトークンも生きる。後から消し直すか。

  シナリオ: 親の削除と同時に子を作っても、子は残らない
    もし "light-1" の子の作成と、"light-1" の削除が同時に起きる
    ならば 子は作られずに断られるか、作られて親と一緒に消える

  シナリオ: マシンのトークンはマシンの寿命に結びつく
    前提 alice が期限 1 時間のトークンで "light-1" を作った
    もし そのトークンが取り消されるか、期限が切れる
    ならば "light-1" のトークンは使い続けられる
    もし "light-1" を消すか、トークンを運ぶ Credential を取り消す
    ならば "light-1" のトークンは使えなくなる
    かつ "light-1" が作った子孫のトークンも使えなくなる

  シナリオ: 孫を作れるのは、方針が深さを許すときだけ
    前提 alice が方針 { depth: 2, max_children: 2 } つきのマシン "top" を作った
    もし "top" が、自分より深いか広い方針つきの子を作ろうとする
    ならば 403 で断られる
    もし "top" が、depth 1 の方針つきの子 "mid" を作る
    かつ "mid" が子 "leaf" を作る
    ならば "top" のトークンで "leaf" を読める
    かつ "top" のトークンで読むイベントに "leaf" のものが含まれる
    もし "top" を消す
    ならば "mid" と "leaf" も消える
