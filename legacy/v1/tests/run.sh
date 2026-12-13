#!/bin/sh
# Smoke tests for minibox. Usage: tests/run.sh [path-to-minibox]
B=${1:-./target/release/minibox}
T=$(mktemp -d /tmp/minibox-test.XXXXXX)
mkdir -p "$T/box" "$T/secret"
echo "TOP SECRET" > "$T/secret/key"
ln -s "$T/secret" "$T/box/escape"          # symlink pointing out of the box
ln -s ../secret/key "$T/box/escape2"       # relative symlink escape

pass=0; fail=0
check() { # name expected-exit-status(0 = success, x = failure) cmd...
    name=$1; want=$2; shift 2
    out=$("$@" 2>&1); got=$?
    if { [ "$want" = 0 ] && [ $got -eq 0 ]; } || { [ "$want" = x ] && [ $got -ne 0 ]; }; then
        pass=$((pass+1)); echo "PASS  $name"
    else
        fail=$((fail+1)); echo "FAIL  $name (exit $got)"; echo "$out" | sed 's/^/      /'
    fi
}

check "run a program"                0 $B -- /bin/echo hello
check "read a system file"           0 $B -- cat /etc/hostname
check "read outside policy"          x $B -- cat "$T/secret/key"
check "write inside --rw"            0 $B --rw "$T/box" -- sh -c "echo hi > $T/box/a && cat $T/box/a"
check "relative path inside --rw"    0 $B --rw "$T/box" -- sh -c "cd $T/box && echo rel > b && cat b"
check "write outside --rw"           x $B --rw "$T/box" -- sh -c "echo x > $T/other"
check "write to read-only root"      x $B -- sh -c "echo x >> /etc/hostname"
check "absolute symlink escape"      x $B --rw "$T/box" -- cat "$T/box/escape/key"
check "relative symlink escape"      x $B --rw "$T/box" -- cat "$T/box/escape2"
check "dot-dot escape"               x $B --rw "$T/box" -- cat "$T/box/../secret/key"
check "mkdir + rmdir inside"         0 $B --rw "$T/box" -- sh -c "mkdir $T/box/d && rmdir $T/box/d"
check "rm inside"                    0 $B --rw "$T/box" -- sh -c "touch $T/box/f && /bin/rm $T/box/f"
check "rm outside"                   x $B --rw "$T/box" -- /bin/rm "$T/secret/key"
check "symlink creation blocked"     x $B --rw "$T/box" -- ln -s / "$T/box/root"
check "child processes confined"     x $B -- sh -c "sh -c 'cat $T/secret/key'"
check "/dev/null writable"           0 $B -- sh -c "echo x > /dev/null"
check "exit code passed through"     x $B -- sh -c "exit 3"
check "python runs"                  0 $B -- python3 -c "print(sum(range(10)))"
check "python can't read secret"     x $B -- python3 -c "open('$T/secret/key').read()"
check "network blocked by default"   x $B -- python3 -c "import socket; socket.create_connection(('127.0.0.1', 1))"
check "host unix sockets blocked"    x $B --net -- python3 -c "import socket; s=socket.socket(socket.AF_UNIX); s.connect('/tmp/x.sock')"
check "user namespaces blocked"      x $B -- unshare -U true
[ -f "$T/secret/key" ] || { fail=$((fail+1)); echo "FAIL  secret file was deleted"; }

echo
echo "$pass passed, $fail failed"
[ $fail -eq 0 ]
