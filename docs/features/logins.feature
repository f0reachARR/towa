# language: ja
# 段階 2g：マシンの外でのログイン。towa-api が GitHub App の device flow を行い、
# トークンを Credential の値として持ち、期限の前に更新する（docs/design/logins.md）。

機能: マシンの外での GitHub のログイン
  利用者として
  マシンの中のエージェントに、本物のトークンを渡さずに GitHub を使わせたい

  背景:
    前提 運用者が OAuth App "github" を、slot "github.token" に登録している
    かつ 運用者が、api.github.com に "github.token" を入れる ruleset "github" を登録している
    かつ alice は Project "team" の member である

  シナリオ: コードを入れるとログインが終わる
    もし alice が "github" へのログインを始める
    ならば user_code と verification_uri が返り、device_code は返らない
    もし alice がブラウザで user_code を入れて許可する
    ならば ログインは completed になり、alice の個人の Credential ができる
    かつ `credential.login_completed` のイベントが出る

  シナリオ: 呼び出し元が待っていなくても、ログインは終わる
    前提 alice がログインを始め、CLI を止めた
    もし alice がブラウザで許可する
    ならば ログインは completed になる

  シナリオ: マシンの中では、本物のトークンを持たずに使える
    前提 alice のログインで Credential "gh-alice" ができた
    かつ alice の個人のマシン "a-1" が "gh-alice" を結びつけている
    もし "a-1" の中から api.github.com に、プレースホルダーを付けて送る
    ならば GitHub には本物のアクセストークンが届く
    かつ "a-1" の中には、本物のアクセストークンも refresh token もない

  シナリオ: 期限の前に更新され、使い続けられる
    前提 "gh-alice" のアクセストークンの期限が近い
    ならば towa-api が refresh token で更新し、新しい refresh token を書く
    かつ "a-1" の中からの要求には、新しいアクセストークンが付く

  シナリオ: 更新できなくなったら知らせ、ログインし直せば戻る
    前提 "gh-alice" の refresh token が GitHub で使えなくなった
    もし 更新が断られる
    ならば `credential.login_expired` のイベントが出る
    かつ アクセストークンの期限が過ぎると、towa-broker は値を返さない
    もし alice が credential "gh-alice" を指定してログインし直す
    ならば "gh-alice" の値が差し替わり、"a-1" の結びつけはそのまま使える

  シナリオ: 更新の相手が答えないあいだも、ログインは終わらない
    前提 GitHub のトークンのエンドポイントが答えない
    もし 更新の失敗が続いたまま、アクセストークンの期限が過ぎる
    ならば `credential.login_refresh_failing` のイベントが一度だけ出る
    かつ towa-broker は値を返さないが、ログインは active のまま更新を試し続ける
    もし エンドポイントが答えるようになる
    ならば 更新が通り、"a-1" の中からの要求に新しいアクセストークンが付く
    かつ `credential.login_recovered` のイベントが一度だけ出る

  シナリオ: 共有アカウントのログインは、Project の admin が行う
    もし bob（member）が project "team" を指定してログインを始めようとする
    ならば 403 で断られる
    もし carol（admin）が project "team" を指定してログインし、許可する
    ならば Project "team" の共有の Credential ができる

  シナリオ: 拒否と期限切れ
    もし alice がブラウザで拒否する
    ならば ログインは denied になり、Credential はできない
    もし alice がログインを始め、コードの期限まで何もしない
    ならば ログインは expired になる

  シナリオ: マシンのトークンはログインを始められない
    もし マシンの中のエージェントが、マシンのトークンでログインを始めようとする
    ならば 403 で断られる

  シナリオ: ほかの人のログインは読めない
    前提 alice がログインを始めた
    もし bob が そのログインを読もうとする
    ならば 404 で断られる
