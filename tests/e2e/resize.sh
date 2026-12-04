#!/usr/bin/env bash
# Live end-to-end checks for `tab show` sizing (vnc_proxy.rs), in a nested
# user manager that cannot reach a live agent-display (see lib.sh): a
# viewer's resize request resizes only its tab's output (HEADLESS-1, the
# other tab outputs and their positions stay), scale auto and its
# stickiness, Chromium's devicePixelRatio and viewport, clicks landing in
# the shown tab at scale 2, bounds, --view-only / --size / --scale, and the
# output's size coming back when the view ends (disconnect and unshow).
#
# With TigerVNC and Xwayland installed (E2E_TIGERVNC=0 skips it), the real
# vncviewer runs inside a second, throwaway headless sway (5120x2880 at
# scale 1: what an X11 viewer sees on a 5K monitor under Hyprland with
# xwayland:force_zero_scaling) inside the same nested manager, so no
# window opens anywhere else; its tiled window drives RemoteResize.
#
#   cargo build --release && tests/e2e/resize.sh
set -u
export E2E_PREFIX=${E2E_PREFIX:-ad-e2e-resize}
HERE=$(cd "$(dirname "$0")" && pwd)
. "$HERE/lib.sh"
E2E_OUT=${E2E_OUT:-/tmp/$E2E_PREFIX-evidence}
mkdir -p -m 700 "$E2E_OUT"

fails=0
check() { # check NAME CONDITION...
    local name=$1; shift
    if "$@"; then echo "PASS  $name"; else echo "FAIL  $name"; fails=$((fails + 1)); fi
}
run() { echo "\$ $*"; "$@"; rc=$?; echo "[exit $rc]"; }
live_units() {
    systemctl --user show -p Id -p MainPID -p ActiveEnterTimestamp \
        agent-display.service agent-display-browser.service agent-display-vnc.service 2>/dev/null
}
free_port() { python3 -I -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])'; }
outputs() { nsway -t get_outputs -r | jq -c '[.[] | {name, mode: "\(.current_mode.width)x\(.current_mode.height)", scale, rect}]'; }
# "WxH scale" of one output, e.g. "5120x2880 2".
state() { nsway -t get_outputs -r | jq -r --arg o "$1" '.[] | select(.name == $o) | "\(.current_mode.width)x\(.current_mode.height) \(.scale | if . == floor then floor else . end)"'; }
wait_state() { # wait_state OUTPUT "WxH S" [tries]
    local i
    for i in $(seq "${3:-100}"); do [ "$(state "$1")" = "$2" ] && return 0; sleep 0.1; done
    echo "  $1 is $(state "$1"), wanted $2"; return 1
}
# No output's rect overlaps another's.
no_overlap() {
    nsway -t get_outputs -r | jq -e '[.[] | .rect] as $r | [range(0; $r|length) as $i | range($i+1; $r|length) as $j
        | select($r[$i].x < $r[$j].x + $r[$j].width and $r[$j].x < $r[$i].x + $r[$i].width
             and $r[$i].y < $r[$j].y + $r[$j].height and $r[$j].y < $r[$i].y + $r[$i].height)] | length == 0' >/dev/null
}
# Outputs other than $1 (mode, scale and position: tab outputs sit in
# fixed slots, so none moves when another grows).
others() {
    outputs | jq -c --arg o "$1" '[.[] | select(.name != $o)]'
}
title() { ad tab eval "$1" 'document.title' | jq -r .; }
active_viewers() { nsys list-units --plain --no-legend --state=active,activating,deactivating 'agent-display-vnc*' | grep -c .; }

cleanup() { e2e_down; }
trap cleanup EXIT

echo "== live agent-display units before (must be unchanged after)"
live_units | tee "$E2E_OUT/live-before.txt"

echo "== nested manager"
e2e_up || exit 1
run ad start
BJ=$(ad browser start --temp); echo "$BJ"
P=$(jq -r .port <<<"$BJ"); PROFILE=$(jq -r .profile <<<"$BJ")

mkdir -p "$E2E_ROOT/www"
# Records where a click lands, and the page's DPR and viewport.
cat > "$E2E_ROOT/www/size.html" <<'HTML'
<title>size</title>
<body style="margin:0;background:linear-gradient(90deg,#2a6,#26a);font:32px sans-serif;height:100vh">
<p id=p>agent tab: size test</p>
<script>
function show(){p.textContent=`dpr=${devicePixelRatio} ${innerWidth}x${innerHeight}`}
addEventListener('resize',show);show();
addEventListener('mousedown',e=>{document.title=`click ${e.clientX},${e.clientY} dpr=${devicePixelRatio}`});
</script>
HTML
HP=$(free_port)
e2e_env systemd-run --user --quiet --collect --unit=e2e-www -- \
    /usr/bin/python3 -I -m http.server --bind 127.0.0.1 --directory "$E2E_ROOT/www" "$HP" >/dev/null
for _ in $(seq 50); do curl -sf "http://127.0.0.1:$HP/size.html" >/dev/null && break; sleep 0.1; done

AJ=$(ad tab open --port "$P" "http://127.0.0.1:$HP/size.html"); A=$(jq -r .tab <<<"$AJ"); OA=$(jq -r .output <<<"$AJ")
BJ2=$(ad tab open --port "$P" "http://127.0.0.1:$HP/size.html"); B=$(jq -r .tab <<<"$BJ2"); OB=$(jq -r .output <<<"$BJ2")
echo "tab A $A on $OA, tab B $B on $OB"
outputs | jq -c '.[]'
ORIG=$(state "$OA")
OTHERS=$(others "$OA")
check "tab outputs start like HEADLESS-1 (1920x1080 scale 1)" test "$ORIG" = "1920x1080 1"
check "tab outputs sit in their own slots (x = 8192 * N)" \
    bash -c "nsway() { swaymsg -s \"\$(sed -n 's/^SWAYSOCK=//p' '$E2E_ROOT/run/agent-display/env')\" \"\$@\"; }; nsway -t get_outputs -r | jq -e '[.[] | select(.name != \"HEADLESS-1\") | .rect.x == ((.name | ltrimstr(\"HEADLESS-\") | tonumber) * 8192)] | all' >/dev/null"

echo
echo "== 1. interactive show: a 5K viewer's window size, then smaller, then tiny"
ad tab show "$A" --wait-viewer --timeout 120 > "$E2E_OUT/show1.jsonl" 2> "$E2E_OUT/show1.err" &
SP=$!
for _ in $(seq 50); do [ -s "$E2E_OUT/show1.jsonl" ] && break; sleep 0.1; done
head -1 "$E2E_OUT/show1.jsonl"
SOCK=$(head -1 "$E2E_OUT/show1.jsonl" | jq -r .socket)
check "show says it resizes with the viewer" test "$(head -1 "$E2E_OUT/show1.jsonl" | jq -r .resize)" = true
# A maximised viewer on a 5K monitor (5120x2880 minus the bar), then the
# window made smaller, then absurdly small.
timeout 90 python3 -I "$HERE/rfb.py" "unix:$SOCK" "$E2E_OUT/r1.png" --resize 5120 2846 --resize-wait 12 \
    --click 1000 600 --hold 1 > "$E2E_OUT/r1.json" 2> "$E2E_OUT/r1.err" &
RP=$!
# Tab B (same browser, next output) sampled all through the resize.
( end=$((SECONDS + 9)); while ((SECONDS < end)); do ad tab eval "$B" 'devicePixelRatio'; done ) > "$E2E_OUT/b-dpr.txt" 2>/dev/null &
SAMPLER=$!
check "the 5K request resizes only $OA: 5120x2846 at scale 2" wait_state "$OA" "5120x2846 2" 150
outputs | jq -c '.[]' | tee "$E2E_OUT/outputs-5k.jsonl"
check "HEADLESS-1 and $OB unchanged (mode, scale, position)" test "$(others "$OA")" = "$OTHERS"
check "no outputs overlap" no_overlap
for _ in $(seq 100); do [ "$(ad tab eval "$A" 'devicePixelRatio')" = 2 ] && break; sleep 0.1; done
VP=$(ad tab eval "$A" '[devicePixelRatio, innerWidth, innerHeight]' | jq -c .)
echo "tab A in the page: [dpr, innerWidth, innerHeight] = $VP"
check "Chromium renders at devicePixelRatio 2 with a 2560-wide viewport" test "$(jq -c '.[0:2]' <<<"$VP")" = '[2,2560]'
VB=$(ad tab eval "$B" '[devicePixelRatio, innerWidth]' | jq -c .); echo "tab B: [dpr, innerWidth] = $VB"
check "tab B's page is untouched (dpr 1, 1920 wide)" test "$VB" = '[1,1920]'
for _ in $(seq 150); do title "$A" | grep -q '^click' && break; sleep 0.1; done
T=$(title "$A"); echo "tab A title after the viewer's click at (1000,600): $T"
check "the viewer's click at pixel (1000,600) lands in tab A at CSS x=500 (scale 2)" \
    bash -c "grep -Eq '^click 500,[0-9]+ dpr=2$' <<<'$T'"
check "tab B got no click" test "$(title "$B")" = size
wait "$SAMPLER"
echo "tab B devicePixelRatio during the resize: $(sort "$E2E_OUT/b-dpr.txt" | uniq -c | tr '\n' ' ')"
check "tab B stayed at devicePixelRatio 1 in every sample ($(wc -l < "$E2E_OUT/b-dpr.txt"))" \
    bash -c "test -s '$E2E_OUT/b-dpr.txt' && ! grep -qv '^1$' '$E2E_OUT/b-dpr.txt'"
wait "$RP"; cat "$E2E_OUT/r1.json" "$E2E_OUT/r1.err"
check "viewer: wayvnc answered the request (prohibited) and then resized it (server)" \
    bash -c "jq -e 'any(.resizes[]; . == [1,1,5120,2846]) and any(.resizes[]; . == [0,0,5120,2846]) and .width == 5120' '$E2E_OUT/r1.json' >/dev/null"
wait "$SP"; echo "[show exit $?]"; cat "$E2E_OUT/show1.jsonl" | cut -c1-200
check "after the viewer left, $OA is back to $ORIG" wait_state "$OA" "$ORIG"
check "and everything else is as before" test "$(others "$OA")" = "$OTHERS"

echo
echo "-- scale auto is sticky; bounds"
ad tab show "$A" --timeout 120 > "$E2E_OUT/show2.jsonl"
SOCK=$(jq -r .socket "$E2E_OUT/show2.jsonl")
timeout 90 python3 -I "$HERE/rfb.py" "unix:$SOCK" "$E2E_OUT/r2.png" --resize 5120 2846 --resize 1601 1001 \
    --resize 100 100 --resize-wait 4 --hold 0.5 > "$E2E_OUT/r2.json" 2>&1 &
RP=$!
check "5K: scale 2" wait_state "$OA" "5120x2846 2" 150
check "then a 1601x1001 window: 1600x1000, still scale 2 (sticky, whole logical pixels)" wait_state "$OA" "1600x1000 2" 100
check "then 100x100: clamped to 640x480" wait_state "$OA" "640x480 2" 100
wait "$RP"; jq -c .resizes "$E2E_OUT/r2.json"
check "after the viewer left, $OA is back to $ORIG" wait_state "$OA" "$ORIG"
ad tab show "$A" --timeout 120 > "$E2E_OUT/show3.jsonl"
SOCK=$(jq -r .socket "$E2E_OUT/show3.jsonl")
timeout 60 python3 -I "$HERE/rfb.py" "unix:$SOCK" "$E2E_OUT/r3.png" --resize 2560 1440 --hold 0.5 > "$E2E_OUT/r3.json" 2>&1 &
RP=$!
check "a 1440p window on its own: scale 1" wait_state "$OA" "2560x1440 1" 100
wait "$RP"
check "back to $ORIG" wait_state "$OA" "$ORIG"

echo
echo "== 2. --view-only: the size stays (the agent still drives the tab)"
ad tab show "$A" --view-only --timeout 60 > "$E2E_OUT/show4.jsonl"
SOCK=$(jq -r .socket "$E2E_OUT/show4.jsonl")
timeout 60 python3 -I "$HERE/rfb.py" "unix:$SOCK" "$E2E_OUT/r4.png" --resize 5120 2846 --hold 0.5 > "$E2E_OUT/r4.json" 2>&1
cat "$E2E_OUT/r4.json"
check "view-only: request answered prohibited, no resize" \
    bash -c "jq -e 'any(.resizes[]; . == [1,1,5120,2846]) and (.resizes | map(select(.[0] == 0 and .[2] != 1920)) | length) == 0' '$E2E_OUT/r4.json' >/dev/null"
check "view-only: $OA still $ORIG" test "$(state "$OA")" = "$ORIG"

for _ in $(seq 100); do [ "$(active_viewers)" -eq 0 ] && break; sleep 0.1; done
echo
echo "== 3. --size 2560x1440 --scale 2: fixed for the view, back on unshow"
run ad tab show "$A" --size 2560x1440 --scale 2 --timeout 60
check "fixed size applied" wait_state "$OA" "2560x1440 2" 50
SOCK=$(ad tab show "$A" | jq -r .socket)
timeout 60 python3 -I "$HERE/rfb.py" "unix:$SOCK" "$E2E_OUT/r5.png" --resize 5120 2846 --hold 0.5 > "$E2E_OUT/r5.json" 2>&1 &
RP=$!
sleep 4
check "a fixed size ignores the viewer's request" test "$(state "$OA")" = "2560x1440 2"
wait "$RP"; cat "$E2E_OUT/r5.json"
check "rfb saw 2560x1440" bash -c "jq -e '.width == 2560 and .height == 1440' '$E2E_OUT/r5.json' >/dev/null"
check "back to $ORIG once the viewer left" wait_state "$OA" "$ORIG"
run ad tab show "$A" --size 3000x2000 --timeout 60
check "--size 3000x2000 with scale auto: 2" wait_state "$OA" "3000x2000 2" 50
run ad tab unshow "$A"
check "unshow (SIGTERM to the proxy) restores $ORIG" wait_state "$OA" "$ORIG"
check "no viewer left" test "$(active_viewers)" -eq 0
check "HEADLESS-1 and $OB never changed" test "$(others "$OA")" = "$OTHERS"

if [ "${E2E_TIGERVNC:-1}" != 0 ] && command -v vncviewer >/dev/null && command -v Xwayland >/dev/null; then
    echo
    echo "== 4. real TigerVNC ($(pacman -Q tigervnc 2>/dev/null)) in a throwaway 5120x2880 sway"
    VRT=$E2E_ROOT/vrun; mkdir -p -m 700 "$VRT"
    cat > "$E2E_ROOT/viewer-sway.config" <<'CFG'
output HEADLESS-1 mode --custom 5120x2880 position 0 0
xwayland enable
default_border none
default_floating_border none
swaynag_command -
swaybg_command -
CFG
    # A unit of the nested manager, with its own runtime dir.
    e2e_env systemd-run --user --quiet --collect --unit=e2e-viewer-sway \
        -E XDG_RUNTIME_DIR="$VRT" -E WLR_BACKENDS=headless -E WLR_LIBINPUT_NO_DEVICES=1 -E WLR_HEADLESS_OUTPUTS=1 \
        -E HOME="$E2E_ROOT/home" -E PATH=/usr/local/bin:/usr/bin \
        /usr/bin/sway --config "$E2E_ROOT/viewer-sway.config"
    VSOCK=
    for _ in $(seq 100); do
        VSOCK=$(ls "$VRT"/sway-ipc.*.sock 2>/dev/null | head -1); [ -n "$VSOCK" ] && break; sleep 0.1
    done
    VWL=$(ls "$VRT" | grep -E '^wayland-[0-9]+$' | head -1)
    vsway() { swaymsg -s "$VSOCK" "$@"; }
    echo "viewer sway: ${VSOCK:-none} $VWL"
    ad tab show "$A" --wait-viewer --timeout 120 > "$E2E_OUT/show6.jsonl" 2> "$E2E_OUT/show6.err" &
    SP=$!
    for _ in $(seq 50); do [ -s "$E2E_OUT/show6.jsonl" ] && break; sleep 0.1; done
    SOCK=$(head -1 "$E2E_OUT/show6.jsonl" | jq -r .socket)
    vsway exec "env HOME=$E2E_ROOT/home vncviewer -Log '*:stderr:100' $SOCK > $E2E_OUT/vncviewer.log 2>&1" >/dev/null
    check "TigerVNC's tiled 5120x2880 window: $OA 5120x2880 at scale 2" wait_state "$OA" "5120x2880 2" 200
    sleep 2
    e2e_env XDG_RUNTIME_DIR="$VRT" WAYLAND_DISPLAY="$VWL" grim "$E2E_OUT/tigervnc-5k.png"
    VP=$(ad tab eval "$A" '[devicePixelRatio, innerWidth, innerHeight]' | jq -c .)
    echo "tab A behind TigerVNC: $VP; screenshot of the viewer's 5120x2880 screen: $E2E_OUT/tigervnc-5k.png"
    check "page at dpr 2, 2560 wide" test "$(jq -c '.[0:2]' <<<"$VP")" = '[2,2560]'
    check "HEADLESS-1 and $OB unchanged" test "$(others "$OA")" = "$OTHERS"
    vsway '[class="(?i)vncviewer"] floating enable, resize set 2400 1300' >/dev/null
    check "the window made 2400x1300: $OA follows, scale 2 kept" wait_state "$OA" "2400x1300 2" 100
    sleep 1
    e2e_env XDG_RUNTIME_DIR="$VRT" WAYLAND_DISPLAY="$VWL" grim "$E2E_OUT/tigervnc-window.png"
    grep -iE 'resize|desktop size|SetDesktopSize' "$E2E_OUT/vncviewer.log" | head -12
    vsway '[class="(?i)vncviewer"] kill' >/dev/null
    wait "$SP"; echo "[show exit $?]"; tail -2 "$E2E_OUT/show6.jsonl"
    check "TigerVNC closed: $OA back to $ORIG" wait_state "$OA" "$ORIG"
    nsys stop e2e-viewer-sway 2>/dev/null
else
    echo "(TigerVNC section skipped)"
fi

echo
echo "== teardown"
run ad tab close "$A"; run ad tab close "$B"
run ad stop
e2e_down
trap - EXIT
left_units=$(systemctl --user list-units --all --plain --no-legend "$E2E_PREFIX*" | grep -c .)
left_procs=$(pgrep -fc "$E2E_ROOT/")
check "no units, processes or files left" test "$left_units" -eq 0 -a "$left_procs" -eq 0 -a ! -e "$E2E_ROOT" -a ! -e "$PROFILE"
echo "== live agent-display units after"
live_units | tee "$E2E_OUT/live-after.txt"
check "live agent-display units untouched (same pids, same start times)" cmp -s "$E2E_OUT/live-before.txt" "$E2E_OUT/live-after.txt"
echo
echo "$fails check(s) failed; evidence in $E2E_OUT"
exit $((fails > 0))
