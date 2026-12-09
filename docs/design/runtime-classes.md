# runtime class の違い

段階 1b から、towa-node は二つの runtime class を持つ。
`firecracker` は Firecracker の VM、`gvisor` は gVisor（runsc）のサンドボックスである。
towa-api から見ると、どちらも `Hello` で申告される不透明な名前であり、宣言とプロトコルは同じである（[プロトコル](protocols.md#ノードの実装の詳細を出さない)）。
この文書は、名前の裏で、ゲストから見える振る舞いがどう違うかを記録する。

## 同じところ

- 同じ Image から起動する。Image を class ごとに持つ必要はない（[ADR 4](../adr/0004-images.md)）。
- exec の契約（[プロトコル](protocols.md#マシンの中の操作はデータプレーンに分ける)）、止めると開いている流れが `GUEST_UNREACHABLE` で終わること、towa-node が落ちても動き続け、次の towa-node が引き取ることは同じである。
- ディスクは dm-thin のボリュームで、ゲストの書き込みはそこに直接届く（gVisor は `overlay2=none`。[ADR 1](../adr/0001-disk-model.md)）。
- setuid のファイル（sudo など）とファイルの capability は、どちらでも効く。
- 段階 1b では、どちらもネットワークを持たない（`lo` だけ）。

## gVisor で違うところ

- **メモリの上限を超えたとき**：Firecracker では、ゲストのカーネルがプロセスへの割り当てを断り、そのプロセスだけが終わる。gVisor では、サンドボックス全体（Sentry）がホストの cgroup の上限を超え、ホストの OOM killer が Sentry を殺す。マシン全体が落ち、towa-node が起動し直す（その間の exec は消える）。
- **CPU の数**：runsc は、cgroup の CPU の割り当てから数を決め、少なくとも 2 と報告する（`--cpu-num-from-quota`）。`vcpus` が 1 のマシンでも `nproc` は 2 だが、使える CPU の時間は 1 個分に抑えられる。
- **メモリの量**：ゲストに見えるメモリ（`/proc/meminfo` の `MemTotal`）は、宣言の `memory_bytes` のとおりである。Firecracker では、ゲストのカーネルが自分の分を取るので、少し少なく見える。
- **`CAP_NET_RAW`**：gVisor にはない。この capability を持つファイルの実行は `EPERM` になる。
- **`dmesg`**：gVisor の作りものであり、ゲストのカーネルの記録は読めない。
- **ファイルシステムの速さ**：gofer を通るので、メタデータの多い操作（小さいファイルを大量に作るなど）はホストの約 2.8 倍の時間がかかる。fsync はホストとほぼ同じ速さでディスクに届く（PoC の[項目 11](poc/11-gvisor-runtime.md)）。
- **Docker**：確かめていない。gVisor の中の Docker は制約が多いので、Docker を使うマシン（ビルド用のマシンを含む）は Firecracker で作る（[ADR 4](../adr/0004-images.md)）。

## コンソールのログ

コンソールに何を書くかは、ゲストが決める（gVisor では PID 1 の標準出力、Firecracker ではシリアルポート）。
ホストのディスクを埋められないように、どちらの class でも、マシンごとに容量 4 MiB の tmpfs（`log_dir/<スロット>/console`）に置く（2026-12-09 に決定）。

- 満杯になったら、その後の出力は捨てる。ゲストのエージェントは、コンソールへの書き込みに失敗しても落ちない。
- マシンを片付けるとき、最後の 64 KiB を `log_dir/<スロット>.console` としてディスクに残し、tmpfs を外す。起動に失敗したときの原因は、ここで読める。
- ホストを再起動すると、動いていたマシンのコンソールは消える。

## gVisor のサンドボックスに与えている権限

ゲストの root には、Linux の VM の root と同じことができるように、次を与えている。
gVisor では、これらはホストのカーネルではなく Sentry のカーネルに対して働く。

- すべての capability（gVisor にないものは gVisor が外す）。
- `noNewPrivileges` を `false` にし、runsc に `--allow-suid` を付ける（setuid のファイルが効く）。

## 受け入れたこと

2026-12-09、段階 1b の完了のときに次を受け入れた。

- gVisor でメモリの上限を超えると、マシン全体が落ちて起動し直すこと（その間の exec は消える）。
- gVisor のサンドボックスの root に、上の権限を与えること。

## 決めること

- ディスクの I/O の上限（`io.max`）がない。一つのゲストが thin pool を使い切ると、ほかのテナントとホストが遅くなる。
- gVisor のサンドボックスを towa-node が起動した直後に towa-node が落ちると、次の towa-node はそのサンドボックスを動いているものとして引き取り、ネットワークの検証と `Hello` をしないままになる（遮断そのものは runsc の `--network=none` による）。引き取ったときにも検証する。
- exec の同時の数に上限がない。exec の段階（1d）で、マシンごとの上限を付ける。
- エージェントのバイナリは、すべてのサンドボックスに同じホストのファイルを読み取り専用で bind mount している。gVisor の `ro` に穴があれば、テナントをまたいで書き換えられる。サンドボックスごとの写しか、起動ごとのハッシュの確認を考える。
- Firecracker の `a_firecracker_machine_lives_its_whole_life` が、exec の契約の試験を終えたあとの exec で、ときどき落ちる（2026-12-09、段階 1c の時点で 3 回中 1 回、段階 1b の `cdc9cad` でも 4 回中 1 回）。症状は、ゲストへの接続が `h2 protocol error` で切れるか、出力を待つ時間切れである。原因はまだ調べていない。
- gVisor のサンドボックスの `memory.max` は、宣言の `memory_bytes` に Sentry の分の 64 MiB を足した値を、`runsc run` のあとで書く。towa-node が起動し直してマシンを引き取るときには書き直していないので、引き取ったときにも同じ値に揃える（段階 1c の後に直す）。
- gVisor のメモリの上限を超えたときに、マシン全体が落ちる代わりに、ゲストの中のプロセスだけを終わらせる方法があるか（受け入れたうえで、よい方法があれば替える）。
