# 項目 3：gVisor の thin のボリュームの上での checkpoint と restore

- 日付：2026-12-08
- 場所：[項目 1](01-fc-thin-suspend.md) と同じ
- 版：runsc release-20261207.0（プラットフォームは systrap、ネットワークは sandbox）
- スクリプト：`poc/13-gvisor.sh`
- 結果：**合格**（overlay2 の設定によって、ディスクのスナップショットの扱いが変わる）

## 構成

- thin のボリュームをホストで ext4 としてマウントし、OCI の bundle の rootfs にした。PID 1 は Firecracker と同じ最小の init。
- ゲストのアドレスを Firecracker と揃えるため、マシンの netns（`tw-<n>`）の中にもう一段の netns（`tw-<n>-g`）を作り、その中で runsc を動かした。`tw-<n>` での SNAT は Firecracker と同じである。
- runsc は起動のときに、netns の中の eth0 からアドレスを外して自分のネットワークスタックに移す。そのため、同じ netns で起動か restore をし直す前に、アドレスを付け直す必要があった。

## 結果

| overlay2 | ゲストが書いたファイルの置き場所 | checkpoint | checkpoint の大きさ | restore |
| --- | --- | --- | --- | --- |
| `root:self`（既定） | rootfs の中の `.gvisor.filestore.<id>`（ホストからは中身が見えない） | 52 ms | 63 MB | 32 ms |
| `none` | rootfs の ext4（ホストから見える） | 40 ms | 13 MB | 29 ms |

どちらの場合も、次が保たれた。

- tmux、開発用サーバー、ファイルに書き続けるループの PID。
- ゲストが書いた 50 MB のファイルの内容。
- 外への HTTPS（同じ netns のまま）。
- 時刻（gVisor はホストの時刻を使うので、遅れは 0 秒だった）。

`root:self` では、書いた 50 MB が checkpoint のメモリのページ（`pages.img`）に入った。
上の層はファイルで裏打ちされた tmpfs で、その中身はゲストのメモリとして checkpoint に含まれるためである。
`none` では、ファイルは ext4 に直接書かれ、checkpoint はプロセスのメモリだけになった。

## 別のディスクの上での restore（フォークに当たる使い方）

checkpoint の時点で取った thin のスナップショットをマウントし直し、その上で restore した。

- `none`：そのまま戻った。
- `root:self`：最初は失敗した。スナップショットに、動いていたサンドボックスの上の層のファイル（`.gvisor.filestore.<id>`）が写っていて、runsc がそれを作り直そうとして「すでにある」と拒否した。上の層の中身は checkpoint のメモリのページにあるので、restore の前にこのファイルを消すと、PID、ファイルの内容、開発用サーバーが保たれたまま戻った。

## ADR への影響

- ADR 1 の「gVisor では overlay の上の層も thin のボリュームに置き、ディスクのスナップショットに含める」は、そのままでは成り立たない。上の層のファイルは restore のたびに作り直され、中身は checkpoint のメモリに入るためである。gVisor の扱いを次のどちらかに決め直す。
  - **`overlay2=none`**：ゲストの書き込みを thin のボリュームに直接書く。ディスクのスナップショットと checkpoint の役割が Firecracker と同じになり、checkpoint も小さい。代わりに、gVisor の overlay の最適化（gofer を経由しない書き込み）を失う。速さへの影響は測っていない。
  - **`overlay2=root:self`**：書き込みはメモリの側に置き、ディスクのスナップショットは origin の写しとして扱う。restore の前に上の層のファイルを消す手順が要り、書いた量だけ checkpoint が大きくなる。

  ディスクの意味が二つのランタイムで揃うので、`overlay2=none` を第一の候補にする。速さの比較は段階 1b で行う。
- runsc がネットワークのアドレスを netns から外すことを、towa-node の gVisor の実装で扱う（起動と restore の前に付け直す）。
