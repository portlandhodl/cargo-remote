#!/bin/bash
# End-to-end checks against a real server: tests/live/run.sh <host> [binary]
# Makes small throwaway projects locally and under ~/remote-builds-live there,
# and removes both. Needs cargo on both machines.
set -u
HOST=$1; BIN=$(realpath "${2:-target/release/cargo-remote}")
W=$(mktemp -d); RD='~/remote-builds-live'; export HOME_REAL=$HOME XDG_CONFIG_HOME=$W/cfg XDG_CACHE_HOME=$W/cache
P=$W/a/app; R=remote-builds-live; pass=0; fail=0
cr() { (cd "${D:-$P}" && timeout "${T:-300}" "$BIN" -r "$HOST" --remote-dir "$RD" "$@" 2> >(tee "$W/last" >&2)); }
on() { ssh -o BatchMode=yes "$HOST" "$@"; }
# The tool's own output of each run, shown for a failure.
ok() { if [ "$2" = "$3" ]; then pass=$((pass+1)); echo "ok    $1"; else fail=$((fail+1)); echo "FAIL  $1: got '$2', wanted '$3'"; tail -n 25 "$W/last"; fi; }
cleanup() { on "rm -rf ~/$R" ; rm -rf "$W"; rm -f ~/.cache/cargo-remote/projects/*-app ~/.cache/cargo-remote/projects/*-app-????????; }
trap cleanup EXIT
mk() { mkdir -p "$1/src"; printf '[package]\nname = "app"\nversion = "0.1.0"\nedition = "2021"\n' > "$1/Cargo.toml"; echo "fn main() { println!(\"$2\"); }" > "$1/src/main.rs"; }
mk "$P" one; git -C "$P" init -q; printf '/target\n.env\n/uploads\n*.bak\n/gen\n' > "$P/.gitignore"
mkdir -p "$P/uploads" "$P/src/sub" "$P/gen" "$P/migrations"; echo SECRET > "$P/.env"; echo x > "$P/uploads/a"; echo x > "$P/src/z.bak"; echo g > "$P/gen/g.txt"; echo 1 > "$P/migrations/1.sql"

out=$(cr build 2>&1); ok "cold build" $? 0; ok "runs here" "$("$P"/target/debug/app)" one
ok "private files stay home" "$(on "cd ~/$R/app && ls -A .env uploads src/z.bak gen 2>/dev/null | wc -l")" 0
case $out in *'not sending what git ignores'*) ok "and it says so" y y;; *) ok "and it says so" "$out" y;; esac
cr --include gen/g.txt sync 2>/dev/null; ok "--include sends one" "$(on "cat ~/$R/app/gen/g.txt")" g

for mode in auto tar tar-gz tar-inc; do
  echo 2 > "$P/migrations/2.sql"; cr --transfer $mode sync 2>/dev/null; ok "$mode: new file arrives" "$(on "ls ~/$R/app/migrations | tr '\n' ' '")" "1.sql 2.sql "
  rm "$P/migrations/2.sql"; cr --transfer $mode sync 2>/dev/null; ok "$mode: deleted file goes" "$(on "ls ~/$R/app/migrations")" 1.sql
  ok "$mode: build cache survives" "$(on "test -d ~/$R/app/target/debug && echo y")" y
done

# The clock that dates a source is the one that dates the build.
echo 'fn main() { println!("two"); }' > "$P/src/main.rs"; touch -d '2001-01-01' "$P/src/main.rs"
cr build 2>/dev/null; ok "an old-dated edit is rebuilt" "$("$P"/target/debug/app)" two
n=$(cr build 2>&1 | grep -c Compiling); ok "nothing changed, nothing compiled" "$n" 0

printf '#!/bin/sh\necho hi\n' > "$P/tool.sh"; chmod 644 "$P/tool.sh"; cr sync 2>/dev/null; chmod 755 "$P/tool.sh"; cr sync 2>/dev/null
ok "executable bit follows" "$(on "~/$R/app/tool.sh")" hi
mkdir "$P/swap"; echo f > "$P/swap/f"; ln -s ../src/main.rs "$P/swap/l"; ln -s /etc/hostname "$P/abs"; cr sync 2>/dev/null; ok "links inside the project" "$(on "readlink ~/$R/app/swap/l")" ../src/main.rs
ok "links outside are skipped" "$(on "ls -d ~/$R/app/abs 2>/dev/null")" ""
rm -rf "$P/swap"; echo file > "$P/swap"; cr sync 2>/dev/null; ok "directory becomes file" "$(on "cat ~/$R/app/swap")" file
rm "$P/swap"; mkdir "$P/swap"; echo g > "$P/swap/g"; cr sync 2>/dev/null; ok "file becomes directory" "$(on "cat ~/$R/app/swap/g")" g
mkdir "$P/odd"; echo 1 > "$P/odd/-rf"; echo 2 > "$P/odd/a b'c\$(id)é"; echo 3 > "$P/odd/"$'new\nline'
for mode in auto tar-gz; do on "rm -rf ~/$R/app/odd"; cr --transfer $mode sync 2>/dev/null; ok "$mode: odd names" "$(on "cat ~/$R/app/odd/* | sort | tr -d '\n'")" 123; done

head -c 700000000 /dev/urandom > "$P/big.bin"
/usr/bin/time -f %M -o "$W/mem" "$BIN" --help >/dev/null 2>&1; (cd "$P" && /usr/bin/time -f %M -o "$W/mem" "$BIN" -r "$HOST" --remote-dir "$RD" sync 2>/dev/null); ok "700 MB file goes out" "$(on "sha256sum < ~/$R/app/big.bin")" "$(sha256sum < "$P/big.bin")"
ok "in little memory ($(($(tail -1 "$W/mem")/1024)) MB)" "$(($(tail -1 "$W/mem") < 300000))" 1
on "mkdir -p ~/$R/app/target/debug && cp ~/$R/app/big.bin ~/$R/app/target/debug/huge && chmod +x ~/$R/app/target/debug/huge"; rm "$P/big.bin"
cr build >/dev/null 2>&1; ok "and comes back" "$(sha256sum < "$P/target/debug/huge")" "$(on "sha256sum < ~/$R/app/target/debug/huge")"; on "rm ~/$R/app/target/debug/huge"

# A finished build isn't lost to a broken agent.
on "cd ~/$R/.cargo-remote && for a in agent-*; do mv \$a \$a.real; printf '#!/bin/sh\n[ \"\$2\" = --version ] && exec %s.real \"\$@\"\nexit 1\n' ~/$R/.cargo-remote/\$a > \$a; chmod 755 \$a; done"
rm -f "$P/target/debug/app"; cr build --no-sync 2>/dev/null; ok "binaries come back without the agent" "$("$P"/target/debug/app)" two; on "cd ~/$R/.cargo-remote && rm -f agent-*"
cr build -- --profile dev 2>/dev/null; ok "--profile dev" $? 0
rm -f "$P/target/release/app"; cr build --release >/dev/null 2>&1; ok "--release" "$("$P"/target/release/app)" two
echo 'fn main() { broken }' > "$P/src/main.rs"; cr build >/dev/null 2>&1; ok "a failing build fails" $? 101
echo 'fn main() { std::process::exit(7) }' > "$P/src/main.rs"; cr run >/dev/null 2>&1; ok "exit codes come through" $? 7

# Abandoned runs die with us.
echo 'fn main() { loop { std::thread::sleep(std::time::Duration::from_secs(1)) } }' > "$P/src/main.rs"; cr build >/dev/null 2>&1
T=6 cr run >/dev/null 2>&1; sleep 2; ok "a killed run stops on the server" "$(on "pgrep -fc '^target/debug/app' || true")" 0

# Runs take turns; same-named checkouts don't share.
echo 'fn main() { println!("three"); }' > "$P/src/main.rs"; cr build >/dev/null 2>&1 & cr build >/dev/null 2>&1; a=$?; wait $!; ok "two runs at once" "$a$?" 00
Q=$W/b/app; mk "$Q" other; git -C "$Q" init -q; D=$Q cr build >/dev/null 2>&1; cr build >/dev/null 2>&1
ok "same-named checkouts stay apart" "$("$Q"/target/debug/app) $("$P"/target/debug/app)" "other three"

# Editing while it syncs.
(for i in $(seq 150); do echo "fn main() { println!(\"$i\"); } // $(head -c $((RANDOM%5000)) /dev/zero | tr '\0' x)" > "$P/src/main.rs"; sleep 0.03; done) & e=$!
bad=0; for i in 1 2 3 4; do cr sync >/dev/null 2>&1 || bad=$((bad+1)); done; wait $e; ok "edits during a sync" $bad 0
cr build >/dev/null 2>&1; ok "ends on the last edit" "$("$P"/target/debug/app)" 150

# The lockfile is the project's, also where git ignores it.
ok "Cargo.lock comes back when there was none" "$(grep -c 'name = "app"' "$P/Cargo.lock")" 1
echo Cargo.lock >> "$P/.gitignore"; on "rm ~/$R/app/Cargo.lock"; cr build --locked >/dev/null 2>&1; ok "an ignored Cargo.lock still goes" $? 0

# A server where our binary can't run: it builds its own agent.
on "rm -f ~/$R/.cargo-remote/agent-*"; tag=$("$BIN" __agent --version | sed 's/.*+//'); on ": > ~/$R/.cargo-remote/agent-$tag.bad"
out=$(cr sync 2>&1); case $out in *'building the sync agent'*) ok "builds an agent there" "$(on "ls ~/$R/.cargo-remote | grep -c '^agent-src-[0-9a-f]*$'")" 1;; *) ok "builds an agent there" "$out" y;; esac
rm "$P/migrations/1.sql"; out=$(cr sync 2>&1); ok "and uses it" "$(on "ls ~/$R/app/migrations 2>/dev/null")$(echo "$out" | grep -c 'building\|by tar')" 0
mkdir -p "$W/c/nogit"; mk "$W/c/nogit" x; echo .env > "$W/c/nogit/.gitignore"; D=$W/c/nogit cr sync >/dev/null 2>&1; ok "unreadable .gitignore: refuses" $? 2
echo; echo "$pass passed, $fail failed"; [ $fail = 0 ]
