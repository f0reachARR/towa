# Stage 1d's completion, sourced by 1c.sh while its machines run (f, g):
# a terminal session is not cut by towa-api going away, and output is read
# on from where a client left it (detached, or cut off by towa-node dying),
# with nothing missing and nothing twice. Then files, exec and Leases.

# A PTY session's client: stdin from a FIFO held open on fd 7.
client() { local name=$1; shift
  rm -f $D/$name.in; mkfifo $D/$name.in
  towa "$@" < $D/$name.in > $D/$name.out 2> $D/$name.err & cli=$!
  exec 7> $D/$name.in
}
type_in() { printf '%s\n' "$1" >&7; }
# Waits until the session's output has `text`.
seen() { local name=$1 text=$2
  for _ in $(seq 150); do grep -aq -- "$text" $D/$name.out && return 0; sleep 0.2; done
  echo "FAIL: $name: no \"$text\""; cat -v $D/$name.out | tail -20; cat $D/$name.err; exit 1; }
# The offset and exec the client said to come back with.
back() { grep -ao 'towa attach [^ ]* [^ ]* --offset [0-9]*' $D/$1.err | tail -1 || true; }
# `prefix` lines 1..n, each once and in order, across the outputs given.
whole() { local prefix=$1 n=$2; shift 2
  local got; got=$(cat "${@/#/$D/}" | tr -d '\r' | grep -ax "$prefix[0-9]*" | tr '\n' ' ')
  local want; want=$(seq -f "$prefix%g" 1 $n | tr '\n' ' ')
  [ "$got" = "$want" ] || { echo "FAIL: $prefix lines: $got"; exit 1; }; }

pty_resume() { local m=$1 t=$2
  log "$t: a terminal session"
  client $t-1 exec --tty $m sh
  type_in 'echo hello-$((1+1))'; seen $t-1 hello-2

  log "$t: SIGKILL towa-api with the session open"
  kill -9 $api_pid; wait $api_pid 2>/dev/null || true
  type_in 'echo api-down-$((2+2))'; seen $t-1 api-down-4
  start_api; sleep 2
  type_in 'echo api-back-$((3+3))'; seen $t-1 api-back-6

  log "$t: detach mid-output, come back later"
  type_in 'for i in $(seq 1 100); do echo n$i; sleep 0.03; done; echo done-$((4+4))'
  seen $t-1 n20
  printf '\035' >&7; exec 7>&-
  wait $cli || { echo "FAIL: $t: detach exited $?"; cat $D/$t-1.err; exit 1; }
  local again; again=$(back $t-1)
  [ -n "$again" ] || { echo "FAIL: $t: no way back given"; cat $D/$t-1.err; exit 1; }
  sleep 2   # the loop ends while nobody reads
  # shellcheck disable=SC2086
  client $t-2 ${again#towa } --tty
  seen $t-2 done-8
  whole n 100 $t-1.out $t-2.out

  log "$t: SIGKILL towa-node under the session"
  type_in 'for i in $(seq 1 100); do echo k$i; sleep 0.03; done; echo end-$((5+5))'
  seen $t-2 k10
  kill -9 $node_pid; wait $node_pid 2>/dev/null || true
  wait $cli && { echo "FAIL: $t: the client did not see the node go"; exit 1; }
  exec 7>&-
  again=$(back $t-2)
  [ -n "$again" ] || { echo "FAIL: $t: no way back given"; cat $D/$t-2.err; exit 1; }
  start_node
  # A new token each try; the node's data plane comes up with it.
  for _ in $(seq 60); do
    # shellcheck disable=SC2086
    client $t-3 ${again#towa } --tty
    sleep 1
    kill -0 $cli 2>/dev/null && break
    exec 7>&-
  done
  seen $t-3 end-10
  whole k 100 $t-2.out $t-3.out
  type_in 'exit 3'
  local code=0; wait $cli || code=$?
  [ $code = 3 ] || { echo "FAIL: $t: the shell's exit came back as $code"; exit 1; }
  exec 7>&-
}

files_and_exec() { local m=$1 t=$2
  log "$t: files, exec"
  head -c $((5 * 1024 * 1024 + 7)) /dev/urandom > $D/blob
  towa file put $m /tmp/blob --mode 600 < $D/blob | jq -e '.size == 5242887' >/dev/null
  towa file get $m /tmp/blob | cmp - $D/blob || { echo "FAIL: $t: the file came back changed"; exit 1; }
  towa file stat $m /tmp/blob | jq -e '.size == 5242887 and .mode == "600" and .kind == "file"' >/dev/null \
    || { echo "FAIL: $t: stat"; towa file stat $m /tmp/blob; exit 1; }
  local out code=0
  out=$(towa exec $m -- sh -c 'echo out; echo err >&2; exit 7' 2>$D/exec.err) || code=$?
  [ "$out" = out ] && [ $code = 7 ] && grep -q '^err$' $D/exec.err \
    || { echo "FAIL: $t: exec gave '$out', $code"; cat $D/exec.err; exit 1; }
  local l; l=$(towa lease create $m --ttl-secs 60 --note e2e | jq -r .id)
  towa lease list $m | jq -e '.leases | length == 1' >/dev/null
  towa lease rm $l >/dev/null
  towa lease list $m | jq -e '.leases | length == 0' >/dev/null
}

running $f 3; running $g 1
pty_resume $f fc
await "f running" '.observed.phase == "running"' 120 machine show $f
pty_resume $g gv
await "g running" '.observed.phase == "running"' 120 machine show $g
files_and_exec $f fc
files_and_exec $g gv
same "after stage 1d"
