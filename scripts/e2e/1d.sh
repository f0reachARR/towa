# Stage 1d's completion, sourced by 1c.sh while its machines run (f, g):
# a terminal session is not cut by towa-api going away, and output is read
# on from where a client left it (detached, or cut off by towa-node dying),
# with nothing missing and nothing twice. Then files, exec, the listing of execs, port forwarding
# and Leases.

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

# An exec whose client went away is found again by listing the machine's execs, and attached
# to by the listed id from the listed end.
execs_listed() { local m=$1 t=$2
  log "$t: execs listed, attached by the listed id"
  # shellcheck disable=SC2016
  towa exec $m -- sh -c 'echo listed-$((1+1)); while [ ! -e /tmp/go ]; do sleep 0.2; done; echo after; exit 4' \
    < /dev/null > $D/$t-bg.out 2>&1 & local bg=$!
  for _ in $(seq 150); do grep -q listed-2 $D/$t-bg.out && break; sleep 0.2; done
  kill -9 $bg; wait $bg 2>/dev/null || true
  local l; l=$(towa execs $m --running)
  local pick='[.execs[] | select(.argv | join(" ") | test("listed-"))][0]'
  local id; id=$(jq -r "$pick.exec_id" <<<"$l")
  jq -e "$pick | .state == \"running\" and .stdout_end == 9 and .stderr_end == 0" <<<"$l" >/dev/null \
    && jq -e '.execs | all(.state == "running")' <<<"$l" >/dev/null \
    || { echo "FAIL: $t: execs"; echo "$l"; cat $D/$t-bg.out; exit 1; }
  towa attach $m "$id" --offset 9 < /dev/null > $D/$t-att.out 2> $D/$t-att.err & local att=$!
  sleep 1
  towa file put $m /tmp/go < /dev/null > /dev/null
  local code=0; wait $att || code=$?
  [ $code = 4 ] && [ "$(cat $D/$t-att.out)" = after ] \
    || { echo "FAIL: $t: attach by the listed id gave $code"; cat $D/$t-att.out $D/$t-att.err; exit 1; }
  towa execs $m | jq -e --arg id "$id" \
    '.execs[] | select(.exec_id == $id) | .state == "exited" and .exit_code == 4 and .stdout_end == 15' >/dev/null \
    || { echo "FAIL: $t: the exec is not listed as exited"; towa execs $m; exit 1; }
}

# A TCP client: sends stdin, shuts its writing side, and writes what came back to stdout. A
# reset (towa port-forward drops a connection it could not forward) ends it like an EOF.
PYCLIENT='
import socket, sys
host, port = sys.argv[1].rsplit(":", 1)
s = socket.create_connection((host, int(port)))
try:
    s.sendall(sys.stdin.buffer.read())
    s.shutdown(socket.SHUT_WR)
    while True:
        d = s.recv(65536)
        if not d:
            break
        sys.stdout.buffer.write(d)
except (ConnectionResetError, BrokenPipeError):
    pass
'
# In the machine (perl-base): echoes what its client wrote once it is done writing, $1 times.
PLSERVER='use IO::Socket::INET; $| = 1;
my $l = IO::Socket::INET->new(LocalAddr => "127.0.0.1", LocalPort => 18080, Listen => 8, ReuseAddr => 1) or die "$!";
print "listening\n";
for (1 .. $ARGV[0]) { my $c = $l->accept or die "$!"; binmode $c; local $/; my $d = <$c>; print $c $d; close $c; }'

# towa port-forward to a server in the machine: a round trip, several MiB both ways, and a port
# nothing listens on (reported, and the listeners go on).
ports_forwarded() { local m=$1 t=$2
  log "$t: port forwarding"
  towa exec $m -- perl -e "$PLSERVER" 3 < /dev/null > $D/$t-srv.out 2>&1 & local srv=$!
  for _ in $(seq 150); do grep -q listening $D/$t-srv.out && break; sleep 0.2; done
  grep -q listening $D/$t-srv.out || { echo "FAIL: $t: no server"; cat $D/$t-srv.out; exit 1; }
  towa port-forward $m 0:18080 127.0.0.1:0:18081 > $D/$t-pf.out 2> $D/$t-pf.err & local pf=$!
  for _ in $(seq 50); do [ "$(wc -l < $D/$t-pf.out)" -ge 2 ] && break; sleep 0.2; done
  local to=$(jq -r 'select(.port == 18080) | .local' $D/$t-pf.out)
  local none=$(jq -r 'select(.port == 18081) | .local' $D/$t-pf.out)
  [ -n "$to" ] && [ -n "$none" ] || { echo "FAIL: $t: port-forward printed"; cat $D/$t-pf.out $D/$t-pf.err; exit 1; }
  local got; got=$(printf 'ping-%s' $((6*7)) | python3 -c "$PYCLIENT" "$to")
  [ "$got" = ping-42 ] || { echo "FAIL: $t: the round trip gave '$got'"; cat $D/$t-pf.err; exit 1; }
  # Nothing on 18081: that connection ends, the listeners stay.
  got=$(printf x | python3 -c "$PYCLIENT" "$none")
  [ -z "$got" ] && grep -q 'nothing listens on port 18081 in the machine' $D/$t-pf.err \
    || { echo "FAIL: $t: the refused port"; cat $D/$t-pf.err; exit 1; }
  head -c $((6 * 1024 * 1024 + 3)) /dev/urandom > $D/pblob
  python3 -c "$PYCLIENT" "$to" < $D/pblob > $D/pblob.back
  cmp $D/pblob $D/pblob.back || { echo "FAIL: $t: the transfer came back changed"; ls -l $D/pblob*; cat $D/$t-pf.err; exit 1; }
  got=$(printf again | python3 -c "$PYCLIENT" "$to")
  [ "$got" = again ] || { echo "FAIL: $t: after the refusal and the transfer, '$got'"; cat $D/$t-pf.err; exit 1; }
  local code=0; wait $srv || code=$?
  [ $code = 0 ] || { echo "FAIL: $t: the server exited $code"; cat $D/$t-srv.out; exit 1; }
  kill $pf; wait $pf 2>/dev/null || true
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
  execs_listed $m $t
  ports_forwarded $m $t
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
