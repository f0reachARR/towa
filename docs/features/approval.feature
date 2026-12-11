# language: ja
# 段階 2d：拒否、イベント、期限つきの許可、再試行による承認の流れ。
# towa は承認の依頼を資源として持たない。待つことと、誰に尋ねるかは上位層の役目。

機能: 外への通信の承認
  マシンの中のエージェントとして
  拒否された宛先への通信を、人の承認を経て使いたい
  承認者として
  必要な宛先だけを、期限つきで、そのマシンだけに許したい

  背景:
    前提 マシン "light-1" が egress のネットワークで動いている
    かつ "light-1" の profile は blocked.test を許していない

  シナリオ: 許可で直る拒否は、それとわかるイベントになる
    もし "light-1" の中から blocked.test に送る
    ならば kanata が 403 で拒否する
    かつ `machine.egress_denied` のイベントが出て、grantable が真である

  シナリオアウトライン: 許可で直らない拒否
    もし "light-1" の中から <宛先> に送り、<理由> で拒否される
    ならば イベントの grantable は偽である

    例:
      | 宛先                          | 理由                         |
      | deny の規則に当たる宛先        | path-denied                  |
      | 内部のアドレスに解決される名前 | private-address              |
      | 注入されない宛先へのプレースホルダー | placeholder-to-unbound-host |

  シナリオ: 再試行し続けても、新しい宛先の拒否は埋もれない
    もし "light-1" が 1 分のあいだに blocked.test に 25 回送り、その途中で new.test にも送る
    ならば blocked.test の拒否のイベントは 1 件で、残りは件数にまとめられる
    かつ new.test の拒否のイベントも出る

  シナリオ: エージェントは、自分の拒否を towa-mcp で知る
    前提 "light-1" の中から blocked.test への TLS の接続が拒否された（hint はゲストに届かない）
    もし エージェントが egress_status を自分のマシンについて呼ぶ
    ならば blocked.test の拒否と、grantable が真であることが返る
    かつ 次に渡す cursor が返る

  シナリオ: 許可が効いたことを知ってから再試行する
    前提 上位層が拒否のイベントを受け、承認者が承認した
    もし 上位層が "light-1" に、blocked.test の 80 番への 30 秒の許可を与える
    ならば ノードがそれを適用した時点で `machine.egress_grant_applied` が出る
    かつ エージェントは egress_status でそれを知る
    もし エージェントが再試行する
    ならば kanata は通す
    かつ 同じ Project のほかのマシンからは、まだ拒否される

  シナリオ: 期限が来ると、知らせがあって、ふたたび拒否される
    前提 "light-1" に 30 秒の許可がある
    もし 30 秒が過ぎる
    ならば `machine.egress_grant_expired` が出て、エージェントは egress_status でそれを知る
    かつ blocked.test はふたたび拒否される

  シナリオ: エージェントは自分に許可を与えられない
    前提 "light-1" はマシンのトークンを持つ
    もし そのトークンで、自分か子に許可を与えようとする
    ならば 403 で断られる

  シナリオ: 委任のトークンで許可すると、承認者と上位層の両方が残る
    前提 承認者 carol が、上位層のサービス "approver-bot" にトークンを委任している
    もし approver-bot がそのトークンで "light-1" に許可を与える
    ならば `machine.egress_granted` のイベントの権限の元は carol、持ち主は approver-bot になる
