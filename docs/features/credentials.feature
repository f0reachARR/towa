# language: ja
# 段階 2a：利用者が自分の値を Credential として登録し、towa-broker が使うときに確かめて渡す。
# 「要検討」の注記は、レビューで決めたい点。

機能: 自分の値を Credential として登録し、マシンに結びつける
  利用者として
  自分の API キーやトークンを towa に預けて
  本物の値をゲストに入れずに、自分のマシンから使いたい

  背景:
    前提 運用者が towa-broker を egress の secret source として登録している
    かつ ruleset "github" が slot "token" を持ち、api.github.com の authorization ヘッダーに書く
    かつ alice は Project "dev" の member である

  シナリオ: 自分の値を自分の Credential として登録する
    もし alice が slot "github.token" に値 "ghp_real" を送って Credential を登録する
    ならば Credential の持ち主は alice になる
    かつ 応答にも、イベントにも、DB にも、値 "ghp_real" はそのままの形で残らない

  シナリオ: 結びつけたマシンからは本物の値で届く
    前提 alice の Credential "gh" がある
    もし alice が "gh" を slot "github.token" に結びつけたマシンを作る
    かつ マシンの中のプロセスがプレースホルダーを authorization ヘッダーに書いて api.github.com に送る
    ならば api.github.com には本物の値が届く
    かつ マシンの中のどこにも本物の値はない

  シナリオ: 結びつけていないマシンには値が渡らない
    前提 alice の Credential "gh" がある
    もし alice が "gh" を結びつけずにマシンを作る
    ならば towa-broker は、そのマシンについて "gh" の値を問われても渡さない

  シナリオ: 取り消すと、次に設定が配られた時点から使われなくなる
    前提 alice の Credential "gh" を結びつけたマシンがある
    もし alice が "gh" を取り消す
    ならば ノードが次の設定を適用した後は、プレースホルダーが置き換わらずに送られる
    かつ 預けた値は消え、元に戻せない

  シナリオ: Project を抜けると個人の Credential は使えなくなる
    前提 alice の Credential "gh" を結びつけたマシンがある
    もし alice が Project "dev" から外される
    ならば そのマシンに "gh" の値は渡らない
    # 要検討：Project に戻ると、確認なしに再び渡る（マシンの欄に結びつきが残るため）。これでよいか。

  シナリオアウトライン: 登録できないもの
    もし <誰が> が <内容> で Credential を登録しようとする
    ならば 登録は断られる

    例:
      | 誰が  | 内容                                     |
      | alice | 他人（bob）を持ち主にした値              |
      | alice | Project "dev" で共有する値（admin でない） |
      | alice | 空の値                                   |
      | alice | 64 KiB を超える値                         |
      | alice | slot が field を持つのに value だけ        |
      | 運用者 | towa-broker の source を指す ref          |
    # 要検討：運用者だけは他人を持ち主にして値を登録できる。上位層が代わりに登録する場面を想定。

  シナリオ: field を持つ slot では、inject rule が書く field だけが kanata に渡る
    前提 slot "claude.session" が access_token と refresh_token の field を持つ
    かつ inject rule は access_token だけを書く
    もし alice が両方の field を登録し、マシンに結びつける
    ならば towa-broker は access_token だけを返す
    # 要検討：refresh_token は今は使われない（OAuth の交換は後の段階）。それまで登録を断るべきか。
