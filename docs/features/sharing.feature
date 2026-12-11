# language: ja
# 段階 2f：マシンを操作できる人。共有の一覧（shared_with）が空なら個人のマシン、
# 何かあれば共有のマシン。子孫は根のマシンの一覧に従う（docs/design/sharing.md）。

機能: マシンを操作できる人
  egress の Principal として
  自分の資格情報を持つマシンを、自分だけが操作できるようにしたい
  チームとして
  共有アカウントだけを持つマシンを、皆で使いたい

  背景:
    前提 Project "team" に alice と bob が member としている
    かつ alice は自分の GitHub の Credential "gh-alice" を持っている
    かつ Project "team" は共有の GitHub の Credential "gh-team" を持っている

  シナリオ: 個人のマシンは、本人だけが操作できる
    前提 alice が shared_with を渡さずにマシン "a-1" を作った
    もし bob が "a-1" で exec しようとする
    ならば 403 で断られる
    かつ bob は "a-1" の詳細とイベントを読める

  シナリオ: 本人の委任を受けた上位層は、本人として操作できる
    前提 alice が shared_with を渡さずにマシン "a-1" を作った
    もし alice の委任を受けた Slack のボットが "a-1" で exec する
    ならば exec できる

  シナリオ: 共有のマシンは、一覧の人が操作できる
    前提 alice が shared_with ["project"] でマシン "t-1" を作った
    もし bob が "t-1" で exec する
    ならば exec できる

  シナリオ: 共有のマシンには、個人の Credential を結びつけられない
    前提 alice が shared_with ["project"] でマシン "t-1" を作った
    もし alice が "t-1" の egress に "gh-alice" を結びつけようとする
    ならば 400 で断られる
    もし alice が "t-1" の egress に "gh-team" を結びつける
    ならば 結びつけられる

  シナリオ: 個人の Credential を持つマシンには、人を足せない
    前提 alice の個人のマシン "a-1" が "gh-alice" を結びつけている
    もし alice が "a-1" の shared_with を [bob] にしようとする
    ならば 409 で断られ、"a-1" の "gh-alice" が理由として返る
    もし alice が "a-1" から "gh-alice" を外してから、shared_with を [bob] にする
    ならば bob が "a-1" で exec できる

  シナリオ: 子の個人の Credential も、親の共有を止める
    前提 alice の個人のマシン "a-1" が、子 "a-1-c" を作った
    かつ "a-1-c" が "gh-alice" を結びつけている
    もし alice が "a-1" の shared_with を [bob] にしようとする
    ならば 409 で断られ、"a-1-c" の "gh-alice" が理由として返る

  シナリオ: 子は根の一覧に従う
    前提 alice が shared_with [bob] でマシン "s-1" を作り、"s-1" が子 "s-1-c" を作った
    ならば bob が "s-1-c" で exec できる
    かつ "s-1-c" の shared_with には [bob] が載る
    もし alice が "s-1-c" の shared_with を変えようとする
    ならば 400 で断られる

  シナリオ: 一覧を変えられるのは本人だけ
    前提 alice が shared_with [bob] でマシン "s-1" を作った
    もし bob が "s-1" の shared_with を ["project"] にしようとする
    ならば 403 で断られる

  シナリオ: Project の admin は、個人のマシンに入れないが、消せる
    前提 alice の個人のマシン "a-1" がある
    かつ carol は Project "team" の admin である
    もし carol が "a-1" で exec しようとする
    ならば 403 で断られる
    もし carol が "a-1" の desired_state を deleted に変えようとする
    ならば 403 で断られる
    もし carol が DELETE で "a-1" を消す
    ならば 消せる

  シナリオ: Project の admin も、他人のマシンの一覧は変えられない
    前提 alice が shared_with [bob] でマシン "s-1" を作った
    かつ carol は Project "team" の admin である
    もし carol が "s-1" の shared_with を ["project"] にしようとする
    ならば 403 で断られる

  シナリオ: マシンのトークンは、一覧を変えられない
    前提 alice の個人のマシン "a-1" が、子を作る方針とマシンのトークンを持っている
    もし "a-1" の中のエージェントが、マシンのトークンで "a-1" の子の shared_with を変えようとする
    ならば 403 で断られる

  シナリオ: 一度共有した木は、個人に戻せない
    前提 alice が shared_with [bob] でマシン "s-1" を作った
    もし alice が "s-1" の shared_with を [] にしようとする
    ならば 409 で断られる
    もし alice が "s-1" の shared_with を [carol] にする
    ならば carol が "s-1" で exec でき、bob は 403 で断られる

  シナリオ: 共有の一覧と個人の Credential を一緒には作れない
    もし alice が shared_with ["project"] と "gh-alice" を渡してマシンを作ろうとする
    ならば 400 で断られる

  シナリオ: 子の作成では一覧を渡せない
    前提 alice の個人のマシン "a-1" が、子を作る方針を持っている
    もし "a-1" が shared_with [bob] を渡して子を作ろうとする
    ならば 400 で断られる

  シナリオ: 共有の親の子にも、個人の Credential は結びつけられない
    前提 alice が shared_with ["project"] でマシン "t-1" を作り、"t-1" が子 "t-1-c" を作った
    もし alice が "t-1-c" の egress に "gh-alice" を結びつけようとする
    ならば 400 で断られる

  シナリオアウトライン: 一覧の書き方
    もし alice が shared_with <渡す一覧> でマシンを作る
    ならば マシンの shared_with は <結果> になる

    例:
      | 渡す一覧            | 結果          |
      | [alice]             | []            |
      | [bob, bob]          | [bob]         |
      | ["project", bob]    | ["project"]   |

  シナリオアウトライン: 一覧に書けない Principal
    もし alice が shared_with [<Principal>] でマシンを作ろうとする
    ならば 400 で断られる

    例:
      | Principal                         |
      | Project "team" のメンバーでない人 |
      | 無効にされた Principal             |
      | 種類が machine の Principal        |

  シナリオ: 段階 2f より前のマシン
    前提 2f より前に作ったマシンのうち、"old-1" は個人の Credential を持ち、"old-2" は持たない
    かつ "old-3" は個人の Credential を持たないが、その子 "old-3-c" が持つ
    ならば マイグレーションの後、"old-1" の shared_with は空、"old-2" の shared_with は ["project"] になる
    かつ "old-3" と "old-3-c" の shared_with は空になる
