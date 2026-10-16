#!/usr/bin/env zsh
# tabularasa-demo.sh — a SELECTABLE presentation-verbs demo (ADR-0056). Against a RUNNING,
# already seeded host (run scripts/seed-library.sh first), it applies/reverts individual,
# independent "changes" — each made with nothing but the REST/ACT deploy + data surface — and
# the open tabularasa client picks each up on its own (it live-polls), with ZERO client changes.
#
# Changes:
#   by-series     New view: a "By Series" table              (adds a nav tab)      [deploy verb]
#   dashboard     New view: the Library dashboard            (adds a nav tab)      [deploy verb]
#   home-banner   Home: show a banner callout                                      [data]
#   pages         Detail: show a Pages field                                       [data]
#   dash-decades  Dashboard: add the "titles by decade" chart                      [data]
#   dash-authors  Dashboard: add the by-author table                              [data]
#   ratings       Data model + capability: book ratings — a per-book :rate ACTION,
#                 a Rating field + Rate buttons in detail, ★ badges, a "Top rated"
#                 dashboard chart                                     [data + new verb]
#
# Usage:
#   ./scripts/tabularasa-demo.sh                 # arrow-key TUI: ↑/↓ move, space toggle, a/A all, q quit
#   ./scripts/tabularasa-demo.sh list            # show each change + on/off
#   ./scripts/tabularasa-demo.sh apply  <name…|all>
#   ./scripts/tabularasa-demo.sh revert <name…|all>
#   ./scripts/tabularasa-demo.sh toggle <name…>
set -uo pipefail
cd "$(dirname "$0")/.." || exit 1

B="${RESTACT_BASE_URL:-http://localhost:${RESTACT_TEST_PORT:-8080}}"
V="demo/tabularasa/verbs"
UIJSON="application%2Fvnd.restact.ui%2Bjson"
JSONCT="application%2Fjson"
CHANGES=(by-series dashboard home-banner pages dash-decades dash-authors ratings)

die() { echo "error: $*" >&2; exit 1; }

desc() {
  case "$1" in
    by-series)    echo "New view: a 'By Series' table (adds a nav tab)";;
    dashboard)    echo "New view: the Library dashboard (adds a nav tab)";;
    home-banner)  echo "Home: show a banner callout";;
    pages)        echo "Detail: show a Pages field";;
    dash-decades) echo "Dashboard: add the 'titles by decade' chart (needs dashboard)";;
    dash-authors) echo "Dashboard: add the by-author table (needs dashboard)";;
    ratings)      echo "Data model + capability: book ratings (:rate action, Rating field, Top-rated chart)";;
  esac
}

# ---- REST/ACT helpers -------------------------------------------------------------------
lib_get() { curl -gfsS "$B/v1/library" | python3 -c 'import json,sys; print(json.load(sys.stdin).get(sys.argv[1],""))' "$1"; }
lib_set() {
  python3 - "$B" "$1" "$2" <<'PY'
import json, sys, urllib.request
base, prop, val = sys.argv[1:4]
req = urllib.request.Request(base + "/v1/library", data=json.dumps({prop: val}).encode(),
                             method="PUT", headers={"Content-Type": "application/json"})
urllib.request.urlopen(req).read()
PY
}
verb_exists() {
  code="$(curl -gsS -o /dev/null -w '%{http_code}' "$B/v1/$1")"
  [ "$code" = 200 ]
}
deploy_verb() {  # route file kind produces-encoded
  route="$1"; file="$2"; kind="$3"; produces="$4"
  code="$(curl -gsS -o /dev/null -w '%{http_code}' -X POST -H 'Content-Type: text/javascript' \
          --data-binary @"$file" \
          "$B/v1/modules?verb=${route}&kind=${kind}&lang=text/javascript&produces=${produces}&exec=public")"
  if [ "$code" = 409 ]; then
    curl -gfsS -X PUT -H 'Content-Type: text/javascript' --data-binary @"$file" "$B/v1/${route}/code" >/dev/null
  elif [ "$code" != 201 ] && [ "$code" != 200 ]; then
    die "deploy $route -> HTTP $code"
  fi
}
delete_verb() { curl -gsS -o /dev/null -X DELETE "$B/v1/$1/code" || true; }

# ratings feature: seed/clear rating data across the book objects + the denormalized index.
ratings_data() {  # "on" | "off"
  python3 - "$B" "$1" <<'PY'
import json, sys, urllib.request
base, mode = sys.argv[1:3]
RAT = {"dune":"5","dune-messiah":"4","foundation":"5","foundation-and-empire":"4",
       "neuromancer":"5","left-hand-of-darkness":"5","wizard-of-earthsea":"4","snow-crash":"4"}
def get(p):
    with urllib.request.urlopen(base + "/v1/" + p) as r: return json.loads(r.read())
def put(p, o):
    req = urllib.request.Request(base + "/v1/" + p, data=json.dumps(o).encode(),
                                 method="PUT", headers={"Content-Type": "application/json"})
    urllib.request.urlopen(req).read()
books = json.loads(get("library").get("books", "[]"))
for b in books:
    r = RAT.get(b["id"], "4") if mode == "on" else ""
    if mode == "on": b["rating"] = r
    else: b.pop("rating", None)
    put("library/book/" + b["id"], {"rating": r})
put("library", {"books": json.dumps(books)})
PY
}

# ---- change dispatch --------------------------------------------------------------------
is_on() {
  case "$1" in
    by-series)    verb_exists "library:bySeriesView";;
    dashboard)    verb_exists "library:dashboardView";;
    home-banner)  [ -n "$(lib_get homeBanner)" ];;
    pages)        [ "$(lib_get showPages)" = true ];;
    dash-decades) [ "$(lib_get dashDecades)" = true ];;
    dash-authors) [ "$(lib_get dashAuthors)" = true ];;
    ratings)      [ "$(lib_get capRatings)" = true ];;
    *) return 1;;
  esac
}
apply_change() {
  case "$1" in
    by-series)    deploy_verb "library:bySeriesView" "$V/bySeriesView.js" function "$UIJSON";;
    dashboard)    deploy_verb "library:dashboardView" "$V/dashboardView.js" function "$UIJSON";;
    home-banner)  lib_set homeBanner "8 science-fiction titles. Open the Dashboard for the collection at a glance, or browse By Series.";;
    pages)        lib_set showPages true;;
    dash-decades) lib_set dashDecades true;;
    dash-authors) lib_set dashAuthors true;;
    ratings)      ratings_data on && deploy_verb "library/book/{id}:rate" "$V/rate.js" action "$JSONCT" && lib_set capRatings true;;
  esac
}
revert_change() {
  case "$1" in
    by-series)    delete_verb "library:bySeriesView";;
    dashboard)    delete_verb "library:dashboardView";;
    home-banner)  lib_set homeBanner "";;
    pages)        lib_set showPages false;;
    dash-decades) lib_set dashDecades false;;
    dash-authors) lib_set dashAuthors false;;
    ratings)      ratings_data off && delete_verb "library/book/{id}:rate" && lib_set capRatings false;;
  esac
}
valid_change() { case " ${CHANGES[*]} " in *" $1 "*) return 0;; *) return 1;; esac; }

apply()  { valid_change "$1" || die "unknown change '$1' (see: list)"; apply_change "$1";  echo "  + $1 applied"; }
revert() { valid_change "$1" || die "unknown change '$1' (see: list)"; revert_change "$1"; echo "  - $1 reverted"; }
toggle() { valid_change "$1" || die "unknown change '$1' (see: list)"; if is_on "$1"; then revert "$1"; else apply "$1"; fi; }

print_list() {
  echo "Changes ('x' = applied):"
  for c in "${CHANGES[@]}"; do
    if is_on "$c"; then mark="x"; else mark=" "; fi
    printf "  [%s] %-13s %s\n" "$mark" "$c" "$(desc "$c")"
  done
}

# ---- interactive TUI (arrow keys + space to toggle) -------------------------------------
ESC=$(printf '\033')
C_CUR="${ESC}[36m"; C_ON="${ESC}[32m"; C_DIM="${ESC}[2m"; C_B="${ESC}[1m"; C_R="${ESC}[0m"
typeset -a TUI_ITEMS TUI_STATE
TUI_N=0; TUI_CUR=1; TUI_DREW=0; TUI_STATUS=""; TUI_STTY=""

# Restore the terminal: show the cursor and put the line discipline back the way we found it.
tui_restore() {
  printf '%s[?25h' "$ESC"
  [ -n "$TUI_STTY" ] && stty "$TUI_STTY" 2>/dev/null
}

tui_draw() {
  local total=$((TUI_N + 4))
  [ "$TUI_DREW" -eq 1 ] && printf '%s[%dA' "$ESC" "$total"
  TUI_DREW=1
  local cols; cols=$(tput cols 2>/dev/null || echo 80)
  printf '\r%s[2K  %stabularasa live changes%s   %s↑/↓%s move · %sspace%s toggle · %sa%s all-on · %sA%s all-off · %sq%s quit\n' \
    "$ESC" "$C_B" "$C_R" "$C_B" "$C_R" "$C_B" "$C_R" "$C_B" "$C_R" "$C_B" "$C_R" "$C_B" "$C_R"
  printf '\r%s[2K\n' "$ESC"
  local i=1 cur box text it
  for it in "${TUI_ITEMS[@]}"; do
    if [ "$i" -eq "$TUI_CUR" ]; then cur="${C_CUR}❯${C_R}"; else cur=" "; fi
    if [ "${TUI_STATE[i]}" -eq 1 ]; then box="${C_ON}[x]${C_R}"; else box="[ ]"; fi
    text=$(printf '%-13s %s' "$it" "$(desc "$it")")
    text=${text:0:$((cols - 8))}
    if [ "$i" -eq "$TUI_CUR" ]; then text="${C_B}${text}${C_R}"; fi
    printf '\r%s[2K %b %b %b\n' "$ESC" "$cur" "$box" "$text"
    i=$((i + 1))
  done
  printf '\r%s[2K\n' "$ESC"
  printf '\r%s[2K  %s%s%s\n' "$ESC" "$C_DIM" "$TUI_STATUS" "$C_R"
}

tui_toggle() {  # index
  local index="$1" it="${TUI_ITEMS[$1]}"
  TUI_STATUS="working on ${it}…"; tui_draw
  if [ "${TUI_STATE[index]}" -eq 1 ]; then
    if revert_change "$it" && ! is_on "$it"; then
      TUI_STATE[index]=0; TUI_STATUS="reverted ${it}"
    else
      TUI_STATUS="could not revert ${it} — the host state is unchanged"
    fi
  elif apply_change "$it" && is_on "$it"; then
    TUI_STATE[index]=1; TUI_STATUS="applied ${it} — watch $B/app update on its own"
  else
    TUI_STATUS="could not apply ${it} — the host state is unchanged"
  fi
}

interactive() {
  # No TTY (piped/CI): the arrow TUI needs a terminal. Fall back to the list + guidance.
  if [ ! -t 0 ] || [ ! -t 1 ]; then
    print_list
    echo
    echo "Not a TTY — use: $0 apply|revert|toggle <name|all>   (run in a terminal for the arrow-key menu)"
    return 0
  fi
  TUI_ITEMS=("${CHANGES[@]}"); TUI_N=${#TUI_ITEMS}
  TUI_STATUS="the client at $B/app updates on its own — no reload"
  local i=1
  for it in "${TUI_ITEMS[@]}"; do if is_on "$it"; then TUI_STATE[i]=1; else TUI_STATE[i]=0; fi; i=$((i + 1)); done
  # Raw, unbuffered input so single keys + arrow ESC-sequences arrive immediately (no Enter).
  TUI_STTY=$(stty -g 2>/dev/null)
  stty -echo -icanon min 1 time 0 2>/dev/null
  printf '%s[?25l' "$ESC"                       # hide cursor
  trap tui_restore EXIT INT TERM
  local key rest
  while true; do
    tui_draw
    IFS= read -rsk1 key || break
    case "$key" in
      "$ESC")
        read -rsk2 -t 0.1 rest || true
        case "$rest" in
          *A) TUI_CUR=$(((TUI_CUR - 2 + TUI_N) % TUI_N + 1));;
          *B) TUI_CUR=$((TUI_CUR % TUI_N + 1));;
          "") break;;                            # lone Esc quits
        esac;;
      k|K) TUI_CUR=$(((TUI_CUR - 2 + TUI_N) % TUI_N + 1));;
      j|J) TUI_CUR=$((TUI_CUR % TUI_N + 1));;
      " ") tui_toggle "$TUI_CUR";;               # space toggles the highlighted change
      a)   local x=1; for it in "${TUI_ITEMS[@]}"; do [ "${TUI_STATE[x]}" -eq 1 ] || { apply_change "$it"; TUI_STATE[x]=1; }; x=$((x + 1)); done; TUI_STATUS="applied all";;
      A)   local y=1; for it in "${TUI_ITEMS[@]}"; do [ "${TUI_STATE[y]}" -eq 1 ] && { revert_change "$it"; TUI_STATE[y]=0; }; y=$((y + 1)); done; TUI_STATUS="reverted all";;
      q|Q) break;;
    esac
  done
  tui_restore
  trap - EXIT INT TERM
  echo
}

# ---- entry ------------------------------------------------------------------------------
curl -gfsS "$B/v1/library:homeView" >/dev/null 2>&1 \
  || die "library:homeView not found — run scripts/seed-library.sh first"

cmd="${1:-menu}"
[ $# -gt 0 ] && shift
case "$cmd" in
  menu) interactive;;
  list) print_list;;
  apply)  [ $# -gt 0 ] || die "apply needs a change name or 'all'"
          for n in "$@"; do if [ "$n" = all ]; then for c in "${CHANGES[@]}"; do apply "$c"; done; else apply "$n"; fi; done
          echo; echo "Applied. Watch $B/app update on its own — no reload.";;
  revert) [ $# -gt 0 ] || die "revert needs a change name or 'all'"
          for n in "$@"; do if [ "$n" = all ]; then for c in "${CHANGES[@]}"; do revert "$c"; done; else revert "$n"; fi; done
          echo; echo "Reverted. The client removes them on its own — no reload.";;
  toggle) [ $# -gt 0 ] || die "toggle needs a change name"
          for n in "$@"; do toggle "$n"; done;;
  -h|--help|help) sed -n '2,30p' "$0";;
  *) die "unknown command '$cmd' (try: list | apply | revert | toggle | menu)";;
esac
