# Read by `sh` on the server, after a line that sets `t` (key type), `b`
# (base64 blob) and `c` (comment). In functions, so that nothing is changed
# before the whole script has arrived.

say() { printf '\nwayterm-key:%s\n' "$1"; }

# fail STEP ERROR
fail() {
  case $2 in *"No space"*|*uota*) set -- full ;; esac
  say "failed:$1"
  exit 0
}

same_key() {
  set -- $1
  [ "${1-}" = "$t" ] && [ "${2-}" = "$b" ]
}

# Sets `found` if the key is in the file, and `open` if its last line is
# unterminated. Options may precede the key type, with blanks inside quotes.
scan() {
  found= open=
  while read -r l || { [ -n "$l" ] && open=1; }; do
    l=${l%"$cr"}
    case $l in
      '#'*) continue ;;
      *"$b"*) ;;
      *) continue ;;
    esac
    if same_key "$l"; then
      found=1
      continue
    fi
    quoted=
    while :; do
      case $l in
        '') break ;;
        '\"'*) l=${l#??} ;;
        '"'*)
          if [ "$quoted" ]; then quoted=; else quoted=1; fi
          l=${l#?} ;;
        ' '*|"$tab"*)
          [ "$quoted" ] || break
          l=${l#?} ;;
        *) l=${l#?} ;;
      esac
    done
    if same_key "$l"; then found=1; fi
  done < "$f"
}

main() {
  LC_ALL=C
  export LC_ALL
  PATH=$PATH:/usr/sbin:/sbin
  set -f
  umask 077
  cr=$(printf '\r')
  tab=$(printf '\t')
  [ -n "${HOME-}" ] || fail home ''
  d=$HOME/.ssh
  f=$d/authorized_keys

  [ -d "$d" ] || err=$(mkdir "$d" 2>&1) || fail directory "$err"
  [ -e "$f" ] || err=$( { : >> "$f"; } 2>&1 ) || fail create "$err"
  [ -f "$f" ] && [ -r "$f" ] || fail read ''
  chmod go-w "$d" "$f" 2>/dev/null

  scan
  result=present
  if [ -z "$found" ]; then
    end=
    [ -z "$open" ] || end='
'
    err=$(printf '%s%s\n' "$end" "$t $b${c:+ $c}" | { cat >> "$f"; } 2>&1) ||
      fail write "$err"
    scan
    [ "$found" ] || fail check ''
    result=added
  fi
  if command -v restorecon >/dev/null 2>&1; then
    restorecon -F "$d" "$f" >/dev/null 2>&1 </dev/null
  fi
  say "$result"
}

main
