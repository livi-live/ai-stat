#!/bin/sh
# ai-stat installer for Linux. Run it with: sh install.sh
# The body is one subshell, which sh reads in full before running any of it,
# so the script also works when piped to sh: curl -fsSL URL | sh
(
set -eu
case "$(uname -sm)" in
  "Linux x86_64") bin=ai-stat-linux-x86_64 ;;
  "Linux aarch64") bin=ai-stat-linux-aarch64 ;;
  *) echo "No release binary for this system. Build from source instead." >&2; exit 1 ;;
esac
tmp=$(mktemp -d)
committed=no
# The journal of what this run did, and the notes it prints at the end, are
# kept as numbered files in $tmp, so that this runs in any POSIX sh.
nrec=0
nnote=0
say() {
  nnote=$((nnote + 1))
  printf '%s\n' "$1" > "$tmp/note.$nnote"
}
record() {
  nrec=$((nrec + 1))
  printf '%s' "$1" > "$tmp/rec.$nrec.kind"
  printf '%s' "$2" > "$tmp/rec.$nrec.path"
  printf '%s' "$3" > "$tmp/rec.$nrec.work"
  printf '%s' "${4:-}" > "$tmp/rec.$nrec.id"
}
# Sets $got to the contents of the file $1, trailing newlines included.
slurp() {
  got=$(cat "$1" && printf x)
  got=${got%x}
}
# Prints $1 quoted for a shell command, as bash's printf %q would.
quote() {
  sq=$(printf '\047')
  case $1 in
    "") printf '%s' "$sq$sq" ;;
    *[!ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_./:@%+=,-]*)
      printf '%s' "$sq"
      rest=$1
      while :; do
        case $rest in
          *"$sq"*)
            printf '%s' "${rest%%"$sq"*}"
            printf '%s' "$sq\\$sq$sq"
            rest=${rest#*"$sq"}
            ;;
          *)
            printf '%s' "$rest"
            break
            ;;
        esac
      done
      printf '%s' "$sq"
      ;;
    *) printf '%s' "$1" ;;
  esac
}
id_of() { stat -c %d:%i "$1" 2>/dev/null; }
# True only for a file or link that this run put there.
mine() { [ -n "$2" ] && [ "$(id_of "$1")" = "$2" ]; }
undo() {
  undo_ok=yes
  i=$nrec
  while [ "$i" -ge 1 ]; do
    slurp "$tmp/rec.$i.kind"; kind=$got
    slurp "$tmp/rec.$i.path"; p=$got
    slurp "$tmp/rec.$i.work"; w=$got
    slurp "$tmp/rec.$i.id"; id=$got
    case $kind in
      file)
        if [ -n "$w" ] && { [ -e "$w/old" ] || [ -L "$w/old" ]; }; then
          if mine "$p" "$id"; then mv -fT "$w/old" "$p"; else mv -nT "$w/old" "$p"; fi
          if [ -e "$w/old" ] || [ -L "$w/old" ]; then
            undo_ok=no
            echo "Could not restore $p. The previous file is $w/old" >&2
          fi
        elif mine "$p" "$id"; then
          rm -f "$p" || undo_ok=no
        fi ;;
      dir) rmdir "$p" 2>/dev/null || true ;;
      tree) rm -rf "$p" || undo_ok=no ;;
    esac
    if [ -n "$w" ]; then rm -f "$w/new"; rmdir "$w" 2>/dev/null || true; fi
    i=$((i - 1))
  done
  [ "$undo_ok" = yes ]
}
finish() {
  status=$?
  trap '' HUP INT TERM
  set +e
  if [ "$committed" = no ]; then
    if undo; then
      echo "Install failed: nothing is left changed." >&2
    else
      echo "Install failed, and not everything could be restored (see above)." >&2
    fi
    [ "$status" -ne 0 ] || status=1
  fi
  rm -rf "$tmp"
  exit "$status"
}
trap finish EXIT
trap 'exit 130' HUP INT TERM
# Only prints what to run: the installer never asks for more rights itself.
cannot() {
  folder=${1%/*}
  echo "Cannot replace or create $1" >&2
  if [ -d "$1" ] && [ ! -L "$1" ] && [ -w "$folder" ]; then
    printf 'It is a folder. Move it away, for example:\n  mv %s %s\n' "$(quote "$1")" "$(quote "$1.moved")" >&2
  elif [ -d "$folder" ] && [ ! -w "$folder" ]; then
    if [ "$(stat -c %u "$folder")" = "$(id -u)" ]; then
      printf 'Its folder is read-only. To allow writing, run:\n  chmod u+w %s\n' "$(quote "$folder")" >&2
    else
      printf 'Its folder belongs to another user. To take it back, run:\n  sudo chown %s %s\n' "$(quote "$(id -un)")" "$(quote "$folder")" >&2
    fi
  elif [ "${2:-}" = taken ] && { [ -e "$1" ] || [ -L "$1" ]; }; then
    echo "Something else created it during the install; it was left alone." >&2
  elif [ "${2:-}" = move ]; then
    printf 'To remove the old file, run:\n  sudo rm %s\n' "$(quote "$1")" >&2
    printf 'If that is refused too, unlock it first:\n  sudo chattr -i %s\n' "$(quote "$1")" >&2
  else
    echo "See the error above and fix it." >&2
  fi
  echo "Then run the installer again." >&2
  exit 1
}
mkd() {
  [ ! -d "$1" ] || return 0
  if [ -e "$1" ] || [ -L "$1" ]; then
    printf 'Cannot create the folder %s: something else has that name. Move it away, then run the installer again.\n' "$1" >&2
    exit 1
  fi
  mkd "${1%/*}"
  mkdir "$1" || cannot "$1"
  record dir "$1" ""
}
# Puts a copy of $1 at $2 with mode $3. The previous file is moved, so that its
# owner and mode survive, and kept until the whole install has worked.
replace() {
  t=$2
  [ -L "$t" ] || [ ! -d "$t" ] || cannot "$t"
  w=$(mktemp -d "${t%/*}/.ai-stat-old.XXXXXX") || cannot "$t"
  record file "$t" "$w"
  { cp "$1" "$w/new" && chmod "$3" "$w/new"; } || cannot "$t"
  printf '%s' "$(id_of "$w/new")" > "$tmp/rec.$nrec.id"
  if [ -e "$t" ] || [ -L "$t" ]; then mv -T "$t" "$w/old" || cannot "$t" move; fi
  # Never over a file that has appeared since; a skipped move leaves $w/new.
  mv -nT "$w/new" "$t" || true
  [ ! -e "$w/new" ] || cannot "$t" taken
}
# True when the checksum line $1 is a hash, one space, a space or *, and then
# exactly the file name $2.
named_here() {
  case $1 in
    *"
"*) return 1 ;;
  esac
  hash=${1%"${1#????????????????????????????????????????????????????????????????}"}
  [ "${#hash}" -eq 64 ] || return 1
  case $hash in
    *[!0123456789abcdef]*) return 1 ;;
  esac
  rest=${1#"$hash"}
  [ "$rest" = "  $2" ] || [ "$rest" = " *$2" ]
}
url=https://github.com/livi-live/ai-stat/releases/latest/download
for file in "$bin" ai-stat-skill.md ai-stat-skill-reference.md; do
  for name in "$file" "$file.sha256"; do
    curl -q -fsSL --proto '=https' --tlsv1.2 -o "$tmp/$name" "$url/$name"
  done
  # A checksum file that names another path would leave the download unchecked.
  sum=$(cat "$tmp/$file.sha256")
  named_here "$sum" "$file" ||
    { echo "Unexpected contents in $file.sha256" >&2; exit 1; }
done
(cd "$tmp" && sha256sum -c "$bin.sha256" ai-stat-skill.md.sha256 ai-stat-skill-reference.md.sha256)
mkd "$HOME/.local/bin"
replace "$tmp/$bin" "$HOME/.local/bin/ai-stat" 755
say "Binary: installed to $HOME/.local/bin/ai-stat"
case ":$PATH:" in *":$HOME/.local/bin:"*) ;; *) say "Note: add ~/.local/bin to your PATH." ;; esac
new="$tmp/ai-stat-skill.md"
ref="$tmp/ai-stat-skill-reference.md"
put() { replace "$new" "$1/SKILL.md" 644; replace "$ref" "$1/REFERENCE.md" 644; }
linked() { [ -L "$1" ] || [ -L "$1/SKILL.md" ] || [ -L "$1/REFERENCE.md" ]; }
skill="$HOME/.agents/skills/ai-stat"
ours() { grep -qs '^name: ai-stat[[:space:]]*$' "$1/SKILL.md" && grep -qs 'ai-stat --agent' "$1/SKILL.md"; }
readable() { [ -f "$1" ] && [ -r "$1" ]; }
skill_complete() { readable "$1/SKILL.md" && readable "$1/REFERENCE.md"; }
ready=yes
why="no skill copy"
if [ ! -e "$skill" ] && [ ! -L "$skill" ]; then
  mkd "$skill"
  put "$skill"
  say "Skill: installed in $skill"
elif linked "$skill" && skill_complete "$skill" && ours "$skill"; then
  say "Skill: kept your linked copy in $skill (not updated)"
elif linked "$skill" && { ! readable "$skill/SKILL.md" || ours "$skill"; }; then
  ready=no
  why="the skill copy is incomplete"
  say "Skill: incomplete. Your linked copy in $skill lacks a readable SKILL.md or REFERENCE.md; left as it is."
  spare=$(mktemp -d "$HOME/.agents/ai-stat-skill-release.XXXXXX") || cannot "$HOME/.agents/ai-stat-skill-release"
  record tree "$spare" ""
  { cp "$new" "$spare/SKILL.md" && cp "$ref" "$spare/REFERENCE.md"; } ||
    { echo "Could not write the release's skill files to $spare." >&2; exit 1; }
  say "The release's two files are in $spare, to copy from."
elif ! ours "$skill"; then
  ready=no
  say "Skill: skipped (left $skill alone, it is something else)"
else
  put "$skill"
  say "Skill: installed in $skill"
fi
add() {
  link="$2/skills/ai-stat"
  if [ ! -d "$2" ]; then
    say "$1: skipped (not found)"
  elif [ "$ready" = no ]; then
    say "$1: skipped ($why)"
  elif [ "$link" -ef "$skill" ]; then
    say "$1: skill installed"
  elif [ ! -e "$link" ] && [ ! -L "$link" ]; then
    mkd "$2/skills"
    if ln -sT "$skill" "$link"; then
      record file "$link" "" "$(id_of "$link")"
    else
      mkd "$link"
      put "$link"
    fi
    say "$1: skill installed"
  elif ! linked "$link" && ours "$link"; then
    put "$link"
    say "$1: skill installed"
  else
    say "$1: skipped (left $link alone)"
  fi
}
add Claude "${CLAUDE_CONFIG_DIR:-$HOME/.claude}"
add Codex "${CODEX_HOME:-$HOME/.codex}"
add Grok "${GROK_HOME:-$HOME/.grok}"
committed=yes
i=1
while [ "$i" -le "$nrec" ]; do
  slurp "$tmp/rec.$i.work"; w=$got
  [ -z "$w" ] || { rm -f "$w/old" && rmdir "$w"; } || say "Note: an old copy is left in $w; you may delete it."
  i=$((i + 1))
done
i=1
while [ "$i" -le "$nnote" ]; do
  cat "$tmp/note.$i"
  i=$((i + 1))
done
)
