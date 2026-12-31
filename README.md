# ai-stat

A small command-line tool that shows how much of your AI coding plan limits is
left, and when each one resets, for Claude Code, Codex and Grok. It can also
report, after the fact, how many tokens your agent sessions used in a project
folder over a time range. It runs when you ask and then exits.

It works with any one of the three: you do not need the others. With one, the
question is usually which model to use, and whether to start now or wait for a
reset. The limits, pace, time to reset and past jobs' values by model are there
to help you decide.

## Recommended install

One command installs the latest release: the program, and the
[agent skill](#agent-skill) for Claude Code, Codex and Grok. It downloads over
HTTPS from the public [releases](https://github.com/livi-live/ai-stat/releases),
with `curl` on Linux and `Invoke-WebRequest` on Windows; no account is needed.
Run it again to update.
The installer never asks for admin rights (no `sudo`, no UAC prompt).

It checks the downloads against their checksums. These come from the same
release as the files, so they show that a download arrived intact; that it is
the GitHub release's own rests on HTTPS. Then it puts:

- the program in `~/.local/bin` (Windows: `%LOCALAPPDATA%\Programs\ai-stat`);
- one copy of the skill in `~/.agents/skills/ai-stat`;
- a link to that copy in the `skills` folder of each tool you have:
  `~/.claude`, `~/.codex` and `~/.grok`, or `CLAUDE_CONFIG_DIR`, `CODEX_HOME`
  and `GROK_HOME` when set. A tool whose folder does not exist is skipped.

It prints what it did for each. A different skill already in one of those places
is left alone. If `~/.agents/skills/ai-stat` is your own link, for example to a
checkout, what it points to is not changed. If that copy lacks a readable
`SKILL.md` or `REFERENCE.md`, the skill is reported as incomplete, and the
release's two files are put in a new folder,
`~/.agents/ai-stat-skill-release` with a random ending, for you to copy from.
The installer prints its name; delete it when you are done.

The program and skill files are replaced together. Each previous file is moved
aside until everything has worked (Linux: into a `.ai-stat-old.*` folder beside
it; Windows: to the same name ending in `.old-` and a random part), then removed.
If any step fails, including the `PATH` change on Windows, the previous files are
put back, what was newly added is removed, and the installer ends with an error.
A file that something else created in the meantime is left alone, and where that
keeps an old file from going back, the installer says where the old one is.
Where a file or folder cannot be replaced, it prints what you can run yourself
before trying again; it never runs that for you. On Windows, an old program that is still running may not be
removable afterwards: the installer then names the leftover file.

On Windows, to have your `PATH` neither read nor changed, set this before pasting
the commands:

```powershell
$env:AI_STAT_NO_PATH = '1'
```

**Linux** (x86-64 or ARM64, bash; there is no macOS binary, so build from source there):

```bash
(
set -eu
case "$(uname -sm)" in
  "Linux x86_64") bin=ai-stat-linux-x86_64 ;;
  "Linux aarch64") bin=ai-stat-linux-aarch64 ;;
  *) echo "No release binary for this system. Build from source instead." >&2; exit 1 ;;
esac
tmp=$(mktemp -d)
committed=no
kinds=() paths=() works=() ids=() notes=()
say() { notes+=("$1"); }
record() { kinds+=("$1"); paths+=("$2"); works+=("$3"); ids+=("${4:-}"); }
id_of() { stat -c %d:%i "$1" 2>/dev/null; }
# True only for a file or link that this run put there.
mine() { [ -n "$2" ] && [ "$(id_of "$1")" = "$2" ]; }
undo() {
  local i p w id ok=yes
  for ((i = ${#kinds[@]} - 1; i >= 0; i--)); do
    p=${paths[i]} w=${works[i]} id=${ids[i]}
    case ${kinds[i]} in
      file)
        if [ -n "$w" ] && { [ -e "$w/old" ] || [ -L "$w/old" ]; }; then
          if mine "$p" "$id"; then mv -fT "$w/old" "$p"; else mv -nT "$w/old" "$p"; fi
          if [ -e "$w/old" ] || [ -L "$w/old" ]; then
            ok=no
            echo "Could not restore $p. The previous file is $w/old" >&2
          fi
        elif mine "$p" "$id"; then
          rm -f "$p" || ok=no
        fi ;;
      dir) rmdir "$p" 2>/dev/null || true ;;
      tree) rm -rf "$p" || ok=no ;;
    esac
    if [ -n "$w" ]; then rm -f "$w/new"; rmdir "$w" 2>/dev/null || true; fi
  done
  [ "$ok" = yes ]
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
  local folder=${1%/*}
  echo "Cannot replace or create $1" >&2
  if [ -d "$1" ] && [ ! -L "$1" ] && [ -w "$folder" ]; then
    printf 'It is a folder. Move it away, for example:\n  mv %q %q\n' "$1" "$1.moved" >&2
  elif [ -d "$folder" ] && [ ! -w "$folder" ]; then
    if [ -O "$folder" ]; then
      printf 'Its folder is read-only. To allow writing, run:\n  chmod u+w %q\n' "$folder" >&2
    else
      printf 'Its folder belongs to another user. To take it back, run:\n  sudo chown %q %q\n' "$(id -un)" "$folder" >&2
    fi
  elif [ "${2:-}" = taken ] && { [ -e "$1" ] || [ -L "$1" ]; }; then
    echo "Something else created it during the install; it was left alone." >&2
  elif [ "${2:-}" = move ]; then
    printf 'To remove the old file, run:\n  sudo rm %q\n' "$1" >&2
    printf 'If that is refused too, unlock it first:\n  sudo chattr -i %q\n' "$1" >&2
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
  local t=$2 w
  [ -L "$t" ] || [ ! -d "$t" ] || cannot "$t"
  w=$(mktemp -d "${t%/*}/.ai-stat-old.XXXXXX") || cannot "$t"
  record file "$t" "$w"
  { cp "$1" "$w/new" && chmod "$3" "$w/new"; } || cannot "$t"
  ids[-1]=$(id_of "$w/new")
  if [ -e "$t" ] || [ -L "$t" ]; then mv -T "$t" "$w/old" || cannot "$t" move; fi
  # Never over a file that has appeared since; a skipped move leaves $w/new.
  mv -nT "$w/new" "$t" || true
  [ ! -e "$w/new" ] || cannot "$t" taken
}
url=https://github.com/livi-live/ai-stat/releases/latest/download
for file in "$bin" ai-stat-skill.md ai-stat-skill-reference.md; do
  for name in "$file" "$file.sha256"; do
    curl -q -fsSL --proto '=https' --tlsv1.2 -o "$tmp/$name" "$url/$name"
  done
  # A checksum file that names another path would leave the download unchecked.
  sum=$(cat "$tmp/$file.sha256")
  [[ $sum =~ ^[0-9a-f]{64}\ [\ *](.*)$ && ${BASH_REMATCH[1]} == "$file" ]] ||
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
complete() { readable "$1/SKILL.md" && readable "$1/REFERENCE.md"; }
ready=yes
why="no skill copy"
if [ ! -e "$skill" ] && [ ! -L "$skill" ]; then
  mkd "$skill"
  put "$skill"
  say "Skill: installed in $skill"
elif linked "$skill" && complete "$skill" && ours "$skill"; then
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
for w in "${works[@]}"; do
  [ -z "$w" ] || { rm -f "$w/old" && rmdir "$w"; } || say "Note: an old copy is left in $w; you may delete it."
done
printf '%s\n' "${notes[@]}"
)
```

**Windows** (x86-64 or ARM64, PowerShell):

```powershell
& {
  $ErrorActionPreference = 'Stop'
  $arch = [Runtime.InteropServices.RuntimeInformation]::OSArchitecture
  $bin = if ("$arch" -eq 'Arm64') { 'ai-stat-windows-aarch64.exe' } else { 'ai-stat-windows-x86_64.exe' }
  $tmp = Join-Path ([IO.Path]::GetTempPath()) ([IO.Path]::GetRandomFileName())
  New-Item -ItemType Directory $tmp | Out-Null
  $committed = $false
  $journal = New-Object System.Collections.ArrayList
  $notes = New-Object System.Collections.ArrayList
  $say = {
    param($line)
    [void]$notes.Add($line)
  }
  $exists = {
    param($path)
    [bool](Get-Item -LiteralPath $path -Force -ErrorAction SilentlyContinue)
  }
  # Only prints what to run: the installer never asks for admin rights itself.
  $explain = {
    param($target, $blocked, $problem)
    $quoted = "'" + $blocked.Replace("'", "''") + "'"
    Write-Host "Cannot replace or create $target"
    Write-Host "  $($problem.Exception.GetBaseException().Message)"
    Write-Host 'If a program is using it, close that program normally, then run the installer again.'
    if ($blocked -like '*.exe') {
      Write-Host 'If it is still running after that, you can stop it yourself:'
      Write-Host "  Get-Process | Where-Object { `$_.Path -eq $quoted } | Stop-Process"
    }
    Write-Host 'If it is a permissions problem, run these yourself in an administrator PowerShell:'
    Write-Host "  takeown /F $quoted"
    Write-Host "  icacls $quoted /reset"
    Write-Host 'Then run the installer again in a normal window.'
  }
  # For something of the wrong kind standing where a file or folder belongs.
  $inTheWay = {
    param($path)
    $from = "'" + $path.Replace("'", "''") + "'"
    $to = "'" + "$path.moved".Replace("'", "''") + "'"
    Write-Host "Cannot replace or create $path, because something else has that name. Move it away yourself:"
    Write-Host "  Move-Item -LiteralPath $from -Destination $to"
    Write-Host 'Then run the installer again.'
  }
  $makeDir = {
    param($path)
    if (Test-Path -LiteralPath $path -PathType Container) { return }
    $parent = [IO.Path]::GetDirectoryName($path)
    if ($parent) { & $makeDir $parent }
    try {
      New-Item -ItemType Directory -Path $path | Out-Null
    } catch {
      if (& $exists $path) { & $inTheWay $path } else { & $explain $path $parent $_ }
      throw
    }
    [void]$journal.Add(@{ Kind = 'dir'; Target = $path })
  }
  # Puts a copy of $source at $target. The previous file is renamed, so that its
  # owner and permissions survive, and kept until the whole install has worked.
  $replace = {
    param($source, $target)
    if (Test-Path -LiteralPath $target -PathType Container) {
      & $inTheWay $target
      throw "$target is a folder."
    }
    $id = [IO.Path]::GetRandomFileName()
    $entry = @{ Kind = 'file'; Target = $target; Had = (& $exists $target); Staged = "$target.new-$id"; Backup = "$target.old-$id"; Installed = $false; Hash = (Get-FileHash -LiteralPath $source -Algorithm SHA256).Hash }
    [void]$journal.Add($entry)
    $blocked = [IO.Path]::GetDirectoryName($target)
    try {
      Copy-Item -LiteralPath $source -Destination $entry.Staged
      $blocked = $target
      if ($entry.Had) { Move-Item -LiteralPath $target -Destination $entry.Backup }
      # Without -Force this fails if a file has appeared there since.
      Move-Item -LiteralPath $entry.Staged -Destination $target
      $entry.Installed = $true
    } catch {
      & $explain $target $blocked $_
      throw
    }
  }
  $undo = {
    $restored = $true
    for ($i = $journal.Count - 1; $i -ge 0; $i--) {
      $entry = $journal[$i]
      try {
        if ($entry.Kind -eq 'file') {
          # Only a file this run put there is removed, and then only if there
          # was none before or the old one is ready to go back.
          $back = $entry.Had -and (& $exists $entry.Backup)
          # Nor one that no longer holds what was put there.
          if ($entry.Installed -and ($back -or -not $entry.Had) -and (& $exists $entry.Target) -and
              (Get-FileHash -LiteralPath $entry.Target -Algorithm SHA256).Hash -eq $entry.Hash) {
            Remove-Item -LiteralPath $entry.Target -Force
          }
          # This fails, and is reported, if someone else's file is there now.
          if ($back) { Move-Item -LiteralPath $entry.Backup -Destination $entry.Target }
        } elseif ($entry.Kind -eq 'tree') {
          Remove-Item -LiteralPath $entry.Target -Recurse -Force
        } elseif (& $exists $entry.Target) {
          # A folder or junction made here. This never deletes what is inside.
          [IO.Directory]::Delete($entry.Target)
        }
      } catch {
        $restored = $false
        Write-Host "Could not restore $($entry.Target): $($_.Exception.GetBaseException().Message)"
        if ($entry.Backup -and (& $exists $entry.Backup)) { Write-Host "  The previous file is $($entry.Backup)" }
      }
      # Apart from the restore, so that a failure here cannot skip it.
      if ($entry.Staged -and (& $exists $entry.Staged)) {
        try {
          Remove-Item -LiteralPath $entry.Staged -Force
        } catch {
          Write-Host "Could not remove the temporary file $($entry.Staged); you may delete it."
        }
      }
    }
    $restored
  }
  try {
    # Windows PowerShell 5.1 may not offer TLS 1.2 unless told to, and its
    # progress bar slows downloads badly.
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
    $ProgressPreference = 'SilentlyContinue'
    $url = 'https://github.com/livi-live/ai-stat/releases/latest/download'
    foreach ($file in $bin, 'ai-stat-skill.md', 'ai-stat-skill-reference.md') {
      foreach ($name in $file, "$file.sha256") {
        Invoke-WebRequest -UseBasicParsing -Uri "$url/$name" -OutFile "$tmp\$name"
      }
    }
    foreach ($file in $bin, 'ai-stat-skill.md', 'ai-stat-skill-reference.md') {
      $want = (-split (Get-Content "$tmp\$file.sha256" -Raw))[0]
      if ((Get-FileHash "$tmp\$file" -Algorithm SHA256).Hash -ne $want) { throw "Checksum mismatch: $file" }
    }
    $dir = "$env:LOCALAPPDATA\Programs\ai-stat"
    & $makeDir $dir
    & $replace "$tmp\$bin" "$dir\ai-stat.exe"
    & $say "Binary: installed to $dir\ai-stat.exe"
    $new = "$tmp\ai-stat-skill.md"
    $ref = "$tmp\ai-stat-skill-reference.md"
    $put = {
      param($folder)
      & $replace $new "$folder\SKILL.md"
      & $replace $ref "$folder\REFERENCE.md"
    }
    $skill = "$env:USERPROFILE\.agents\skills\ai-stat"
    $readable = {
      param($file)
      try {
        [IO.File]::OpenRead((Convert-Path -LiteralPath $file -ErrorAction Stop)).Dispose()
        $true
      } catch { $false }
    }
    $ours = {
      param($folder)
      $md = "$folder\SKILL.md"
      (& $readable $md) -and
        (Select-String -LiteralPath $md -Pattern '^name: ai-stat\s*$' -Quiet) -and
        (Select-String -LiteralPath $md -SimpleMatch 'ai-stat --agent' -Quiet)
    }
    $isLink = {
      param($path)
      [bool](Get-Item -LiteralPath $path -Force -ErrorAction SilentlyContinue).LinkType
    }
    $linked = {
      param($folder)
      (& $isLink $folder) -or (& $isLink "$folder\SKILL.md") -or (& $isLink "$folder\REFERENCE.md")
    }
    $complete = {
      param($folder)
      (& $readable "$folder\SKILL.md") -and (& $readable "$folder\REFERENCE.md")
    }
    $ready = $true
    $why = 'no skill copy'
    if (-not (& $exists $skill)) {
      & $makeDir $skill
      & $put $skill
      & $say "Skill: installed in $skill"
    } elseif ((& $linked $skill) -and (& $complete $skill) -and (& $ours $skill)) {
      & $say "Skill: kept your linked copy in $skill (not updated)"
    } elseif ((& $linked $skill) -and (-not (& $readable "$skill\SKILL.md") -or (& $ours $skill))) {
      $ready = $false
      $why = 'the skill copy is incomplete'
      & $say "Skill: incomplete. Your linked copy in $skill lacks a readable SKILL.md or REFERENCE.md; left as it is."
      $spare = "$env:USERPROFILE\.agents\ai-stat-skill-release-$([IO.Path]::GetRandomFileName())"
      New-Item -ItemType Directory $spare | Out-Null
      [void]$journal.Add(@{ Kind = 'tree'; Target = $spare })
      Copy-Item -LiteralPath $new -Destination "$spare\SKILL.md"
      Copy-Item -LiteralPath $ref -Destination "$spare\REFERENCE.md"
      & $say "The release's two files are in $spare, to copy from."
    } elseif (-not (& $ours $skill)) {
      $ready = $false
      & $say "Skill: skipped (left $skill alone, it is something else)"
    } else {
      & $put $skill
      & $say "Skill: installed in $skill"
    }
    foreach ($tool in 'Claude|CLAUDE_CONFIG_DIR|.claude', 'Codex|CODEX_HOME|.codex', 'Grok|GROK_HOME|.grok') {
      $name, $var, $default = $tool -split '\|'
      $root = [Environment]::GetEnvironmentVariable($var)
      if (-not $root) { $root = "$env:USERPROFILE\$default" }
      $link = "$root\skills\ai-stat"
      $item = Get-Item -LiteralPath $link -Force -ErrorAction SilentlyContinue
      if (-not (Test-Path -LiteralPath $root -PathType Container)) {
        & $say "${name}: skipped (not found)"
      } elseif (-not $ready) {
        & $say "${name}: skipped ($why)"
      } elseif (-not $item) {
        & $makeDir "$root\skills"
        try {
          New-Item -ItemType Junction -Path $link -Target $skill | Out-Null
          [void]$journal.Add(@{ Kind = 'link'; Target = $link })
        } catch {
          & $makeDir $link
          & $put $link
        }
        & $say "${name}: skill installed"
      } elseif ($link -eq $skill -or @($item.Target)[0] -eq $skill) {
        & $say "${name}: skill installed"
      } elseif (-not (& $linked $link) -and (& $ours $link)) {
        & $put $link
        & $say "${name}: skill installed"
      } else {
        & $say "${name}: skipped (left $link alone)"
      }
    }
    # Last step that can fail: the old files are still here to go back to.
    if ($env:AI_STAT_NO_PATH -eq '1') {
      & $say "PATH: not read or changed (AI_STAT_NO_PATH=1). The program is in $dir"
    } else {
      try {
        # Read and written in the registry, so that %VAR% entries stay as they are.
        $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true)
        try {
          $path = [string]$key.GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
          $kind = [Microsoft.Win32.RegistryValueKind]::ExpandString
          if ($key.GetValueNames() -contains 'Path') { $kind = $key.GetValueKind('Path') }
          $entries = @($path -split ';' | ForEach-Object { [Environment]::ExpandEnvironmentVariables($_.Trim().Trim('"')).TrimEnd('\') })
          $added = $entries -notcontains $dir
          if ($added) {
            $path = (@($path, $dir) | Where-Object { $_ }) -join ';'
            $key.SetValue('Path', $path, $kind)
          }
        } finally {
          $key.Dispose()
        }
        if ($added) {
          # Removing a variable that is not there tells running programs, such
          # as Explorer, to read the environment again. One that is there is
          # someone's own, and is left alone.
          try {
            $refresh = "AI_STAT_PATH_REFRESH_$PID"
            if ($null -eq [Environment]::GetEnvironmentVariable($refresh, 'User')) {
              [Environment]::SetEnvironmentVariable($refresh, $null, 'User')
            }
          } catch {}
          & $say 'Added to your PATH; open a new terminal.'
        }
      } catch {
        Write-Host "Your PATH could not be changed. To install without changing it, run `$env:AI_STAT_NO_PATH = '1', then run the installer again."
        throw
      }
    }
    $committed = $true
    foreach ($entry in $journal) {
      if ($entry.Kind -eq 'file' -and $entry.Had) {
        try {
          Remove-Item -LiteralPath $entry.Backup -Force
        } catch {
          & $say "Note: the old copy $($entry.Backup) could not be removed (still running?). Delete it later."
        }
      }
    }
    $notes | ForEach-Object { Write-Host $_ }
  } catch {
    # Not "exit", which would close your terminal.
    $global:LASTEXITCODE = 1
    throw
  } finally {
    if (-not $committed) {
      if (& $undo) {
        Write-Host 'Install failed: nothing is left changed.'
      } else {
        Write-Host 'Install failed, and not everything could be restored (see above).'
      }
    }
    Remove-Item -Recurse -Force $tmp
  }
}
```

## Other ways to install

Install with any one of these commands:

```sh
cargo install ai-stat   # builds from crates.io; needs Rust 1.87 or newer
pipx install ai-stat-cli    # installs from PyPI
uv tool install ai-stat-cli # installs from PyPI
```

The PyPI package is named `ai-stat-cli`; the command it installs is `ai-stat`.

These install only the program. To add the agent skill, copy
[`SKILL.md`](https://github.com/livi-live/ai-stat/blob/main/skill/ai-stat/SKILL.md)
and [`REFERENCE.md`](https://github.com/livi-live/ai-stat/blob/main/skill/ai-stat/REFERENCE.md)
from the repository, or download
[`ai-stat-skill.md`](https://github.com/livi-live/ai-stat/releases/latest/download/ai-stat-skill.md)
and [`ai-stat-skill-reference.md`](https://github.com/livi-live/ai-stat/releases/latest/download/ai-stat-skill-reference.md)
from the latest release and save them as `SKILL.md` and `REFERENCE.md`.
Put both in an `ai-stat` folder inside your tool's
[skills folder](#agent-skill).

## Supported tools and platforms

- **Tools:** Claude Code (`claude`), Codex (`codex`) and Grok (`grok`). Install
  and sign in to whichever you use; the others are left out.
- **Platforms:** Linux and Windows, x86-64 and ARM64. The ARM64 builds are
  cross-compiled and less tested than the x86-64 ones; the Windows ARM64 one is
  not run before release.

The CLIs are looked up on your `PATH`. On Windows, `.exe`, `.cmd` and `.bat`
launchers are found.

Grok plan limits need the unified Grok build; session token reports work with
either edition. To install the unified build
([documentation](https://docs.grok.com/build/overview)):

- Windows: `irm https://x.ai/cli/unified/install.ps1 | iex`
- macOS/Linux: `curl -fsSL https://x.ai/cli/unified/install.sh | bash`

## Manual install

To install only the program, download the file for your system from the
[releases page](https://github.com/livi-live/ai-stat/releases). Each has a
`.sha256` checksum file beside it.

The downloads are `ai-stat-linux-x86_64`, `ai-stat-linux-aarch64`,
`ai-stat-windows-x86_64.exe` and `ai-stat-windows-aarch64.exe`. The commands
below are for x86-64; on ARM64, write `aarch64` where they say `x86_64`.

### Linux

The commands are chained with `&&`, so a failed download or a checksum mismatch
stops them. They download into a private temporary folder, which is removed
afterwards.

```sh
(
  url=https://github.com/livi-live/ai-stat/releases/latest/download &&
  tmp=$(mktemp -d) &&
  trap 'rm -rf "$tmp"' EXIT &&
  cd "$tmp" &&
  curl -q -fsSL --proto '=https' --tlsv1.2 -O "$url/ai-stat-linux-x86_64" &&
  curl -q -fsSL --proto '=https' --tlsv1.2 -O "$url/ai-stat-linux-x86_64.sha256" &&
  read -r sum _ < ai-stat-linux-x86_64.sha256 &&
  echo "$sum  ai-stat-linux-x86_64" | sha256sum -c - &&
  chmod +x ai-stat-linux-x86_64 &&
  mkdir -p ~/.local/bin &&
  mv ai-stat-linux-x86_64 ~/.local/bin/ai-stat
)
```

If `~/.local/bin` is not on your `PATH`, add this to `~/.bashrc` (or your shell's
equivalent) and open a new terminal:

```sh
export PATH="$HOME/.local/bin:$PATH"
```

The Linux binary is built on Ubuntu 24.04. On an older system, build from source.

### Windows (PowerShell)

```powershell
& {
  $ErrorActionPreference = 'Stop'
  [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
  $url = 'https://github.com/livi-live/ai-stat/releases/latest/download'
  $file = 'ai-stat-windows-x86_64.exe'
  $tmp = Join-Path ([IO.Path]::GetTempPath()) ([IO.Path]::GetRandomFileName())
  New-Item -ItemType Directory $tmp | Out-Null
  try {
    foreach ($name in $file, "$file.sha256") {
      Invoke-WebRequest -UseBasicParsing -Uri "$url/$name" -OutFile "$tmp\$name"
    }
    $want = (-split (Get-Content "$tmp\$file.sha256" -Raw))[0]
    if ((Get-FileHash "$tmp\$file" -Algorithm SHA256).Hash -ne $want) { throw "Checksum mismatch: $file" }
    $dir = "$env:LOCALAPPDATA\Programs\ai-stat"
    New-Item -ItemType Directory -Force $dir | Out-Null
    Move-Item -Force "$tmp\$file" "$dir\ai-stat.exe"
    # Add the folder to your PATH once, leaving %VAR% entries as they are.
    $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true)
    try {
      $path = [string]$key.GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
      $kind = [Microsoft.Win32.RegistryValueKind]::ExpandString
      if ($key.GetValueNames() -contains 'Path') { $kind = $key.GetValueKind('Path') }
      $entries = @($path -split ';' | ForEach-Object { [Environment]::ExpandEnvironmentVariables($_.Trim().Trim('"')).TrimEnd('\') })
      if ($entries -notcontains $dir) {
        $path = (@($path, $dir) | Where-Object { $_ }) -join ';'
        $key.SetValue('Path', $path, $kind)
        # Removing a variable that is not there makes running programs read
        # the environment again.
        $refresh = "AI_STAT_PATH_REFRESH_$PID"
        if ($null -eq [Environment]::GetEnvironmentVariable($refresh, 'User')) {
          [Environment]::SetEnvironmentVariable($refresh, $null, 'User')
        }
      }
    } finally {
      $key.Dispose()
    }
  } finally {
    Remove-Item -Recurse -Force $tmp
  }
}
```

Open a new terminal afterwards.

## Usage

```
ai-stat                      Plan limits, grouped by 5-hour and weekly windows
ai-stat --verbose, -v        Adds used %, reset times, login, billing, source, tools not in use
ai-stat --json               Machine-readable
ai-stat --agent              One compact JSON line for AI agents
ai-stat --oneline            What is left, on one line

ai-stat sessions [FOLDER] [--since WHEN] [--until WHEN] [--today] [--list] [--json] [--agent] [--save "job name"]
                          [--by day] [--worktrees] [--id SESSION_ID [--include-children]] [--cost [-v]]
ai-stat job start "NAME" [FOLDER] [--allowance N]
ai-stat job stop ["NAME"]
ai-stat jobs [NAME] [-v] [--json [--grouped] | --agent]
ai-stat jobs --compare NAME_A NAME_B [--json | --agent]
ai-stat jobs --recount [--dry-run]
ai-stat reserves [--json | --agent]
ai-stat prices [--json]
ai-stat prices --refresh [--yes]
ai-stat migrate [--dry-run]  Copy settings and jobs from ai-usage (see below)
ai-stat --help
ai-stat --version
ai-stat ... --demo           Sample data (see below)
```

### Demo mode

Add `--demo` to a command to try it, or to take a screenshot, without showing
your own usage: `ai-stat --demo`, `ai-stat --demo -v`,
`ai-stat sessions --demo --list --cost`, `ai-stat jobs --demo`,
`ai-stat reserves --demo`. All the figures, names and reserve rules are made up.
No vendor CLI is run, no log or settings file is read, and nothing is written, so
`--save`, `job start`, `job stop`, `jobs --recount` (even with `--dry-run`),
`prices --refresh` and `migrate` are refused. `sessions` ignores FOLDER and the id given to
`--id`; prices are the built-in table. Help under `--demo` names example settings
paths, not yours.

The output is marked as sample data: a `SAMPLE DATA` line (on `--oneline`, at
the start of the line), and `"sample": true` in `--agent` and `--json` (on each
entry where `--json` is a list). Do not decide anything from it. `--version` and
error messages (on standard error) are not marked.

Plan limits:

```
$ ai-stat
AI usage · my-laptop · Tue Dec 29, 3:30 PM EST

5-HOUR        Left  Resets
Codex Plus     97%    2.2h  ●●●●│●●●●●○
Claude Pro     82%    2.7h  ●●●●●│●●●○○
Grok Premium   n/a     n/a

WEEKLY        Left  Resets
Grok Premium   54%     21h  ●│●●●●○○○○○
Claude Pro     98%     99h  ●●●●●●│●●●○
Codex Plus    100%    165h  ●●●●●●●●●●│
```

The dots at the end of a 5-hour or weekly row show what is **left** (filled) and
what is used (hollow). The line among them marks how much of the window is still
left before it resets, to the nearest tenth: filled dots past the line are spare,
and hollow dots before it mean use is ahead of time. A row has no line when its
reading is stale or has no usable reset time.

Bars are in the plain table only, never with `-v`, `--json`, `--agent` or
`--oneline`. Where the output is piped, the locale is not UTF-8, or `TERM=dumb`,
they are drawn as `####|####--`. On a narrow terminal (under 60 columns, or too
narrow for the row) they are left out. Turn the line off with `--no-time-marker`
or `time-marker = off`, and the whole bar with `--no-bars` or `bars = off`.

A red `!!` line appears above the table only when something needs attention:

- a query failed, or a reading is old (with its age; a reset time that has passed
  is not taken to mean the limit has reset);
- a vendor's reply lacks a limit or figure it normally has (`field_missing`),
  for example after its CLI changed;
- money is being spent, or the login is billed per token;
- the provider says usage is restricted, whatever percentage is left.

Paid use that is only possible, with nothing spent (Claude extra usage, Codex
credits), is a plain note under `-v`. `--agent` and `--json` always list it. For
Grok, only money actually spent raises a warning; `-v` shows the pay-as-you-go
mode as Grok reports it, without reading anything into it.

A red line also appears for a reading that cannot be right (a negative
percentage, a reset time of zero), a live reading whose reset time has already
passed, and Claude readings taken with
`CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC` set, which may be cached.

A tool named on the command line that is not installed or signed in is listed as
"Not in use here".

Where a CLI says it is not signed in, or that the login has expired or was
refused, ai-stat names that vendor's own command: `claude auth login`,
`codex login` or `grok login`, with the account's folder variable where that is
needed to reach the same account. In the table, an expired login is said under
the warning, and a tool that is not signed in gets its line under "Not in use
here" (as with `-v`). `--agent` and `--json` give the same as `hints`. A missing
Grok login file gets no such line, because `grok` is not run then and ai-stat
does not read the file to find out more.

Extra limits for one model (Claude) or one quota bucket (Codex) get their own
rows, such as `Claude Pro · <model>`, only when the tool reports them. `-v` also
counts unused Codex reset credits, including zero, with their expiry dates when
Codex gives them. ai-stat never uses one.
The Claude and Grok CLI replies that ai-stat reads do not include reset grants;
`-v` shows Claude's credit fields when they hold something.

### Options for plan limits

| Option | Effect |
|--------|--------|
| `claude`, `codex`, `grok` or `--tool NAME` | Check and run that tool only |
| `--warn-below PCT` | Warn about any window with PCT percent or less left |
| `--strict` | Exit 4 on a failed, stale or unclear reading, a restriction, a low window, or an `accounts.conf` or `config.toml` error |
| `--human-resets` or `--reset-format human` | Resets as `6d 21h` or `12m` instead of `165h` or `0.2h` |
| `--pace` | Add a pace column to the table |
| `--no-bars` | Table without progress bars (`--bars` shows them despite `bars = off`) |
| `--no-time-marker` | Bars without the line for the time left (`--time-marker` shows it despite `time-marker = off`) |

To keep a choice, create `settings.conf` in the
[settings folder](#extra-accounts) with any of these lines (`#` starts a
comment):

```
reset-format = human
bars = off
time-marker = off
```

The defaults are `reset-format = hours`, `bars = on` and `time-marker = on`. The
command line wins over the file.

**About `--pace`:** it compares what is left with what would be left if the
window were being used evenly. For example, `30pp over` means 30 percentage
points less than that. It is a rough linear guess from the rate so far in the
current window, **not a prediction**, and bursty use will make it wrong. Nobody
can know whether you are "on track". It is left out for unused, old or expired
windows, and windows of unknown length.

### Reserves (optional)

A reserve is a share of a limit you want to keep back, for example 30% of
Claude's weekly limit for your own work. ai-stat only reports it: nothing is
enforced, chosen or blocked, and without the file nothing changes.

Write the rules in `config.toml` in the [settings folder](#extra-accounts):

```toml
[reserves.claude]
weekly = 30            # percent of the limit to keep
5-hour = 10
"weekly Fable" = 20    # one model's limit, when the vendor reports one

[reserves.grok]
weekly = 0
```

- The tables are `[reserves.claude]`, `[reserves.codex]` and `[reserves.grok]`.
  A rule applies to every account of that tool.
- A limit is `5-hour`, `weekly` or `monthly` for the general limits, or a model
  or bucket name as the table shows it (`Fable`, `Opus`), for all of that
  model's windows, or `"weekly Fable"` for one. Quote a name with spaces or
  dots. Case and extra spaces do not matter. `weekly` does not cover a model's
  own limit. Escapes such as `\u0020` are not read.
- The percentage is a number from 0 to 100, without `%`, with at most one decimal
  place and no leading zeros.

With rules set, the table gets a **Usable** column (left minus reserve, never
below zero), `-v` also shows the reserve, and `--json` and `--agent` give
`reservePercent` and `usablePercent` beside `leftPercent`. A limit with no rule
has a reserve of 0. A stale reading has no usable figure (`n/a` in the table,
`null` in `--json`, left out of `--agent`), since it does not say what is left
now. A rule that matches no reported limit is named in a warning.
If the file has a mistake, the line is named and none of the rules are applied.

`ai-stat reserves` prints the rules and their fingerprint without asking any
vendor. The fingerprint stays the same when only the order, spacing, case or
comments change.

**What the percentages cover:** they are the provider's figures for your whole
plan, including use of the vendor's other apps and other computers. The token
counts below come from this computer's logs only, so they cannot fully explain a
percentage.

Tokens used in a project today:

```
$ ai-stat sessions ~/projects/app --today
AI sessions · ~/projects/app · Tue Dec 29, 12:00 AM → Tue Dec 29, 3:30 PM EST · 3 sessions (2 main + 1 subagent)

Tool    Model          Sessions (main+sub)  Input  Output  Cached  Total
Claude  claude-sonnet              2 (1+1)    41k     18k    1.2M   1.3M
Codex   gpt-codex                  1 (1+0)    22k    3.5k    310k   336k
TOTAL                              3 (2+1)    63k     22k    1.5M   1.6M
```

`sessions` counts the usage recorded while working in FOLDER (default: the current
folder) or a folder inside it. A session that moved between projects counts in
each only for what it used there. Grok records no folder per turn, so a Grok
session with several folders counts in full in each. `--list` adds a line per
session, `--save "job name"` keeps the report, and `jobs` lists started jobs and
saved reports, and reprints them by name.

- `--by day` adds totals per local calendar day.
- `--worktrees` includes every git worktree of the folder's repository and shows
  a total for each (needs `git`). A session that worked in several is counted in
  each of their session numbers, with its tokens split among them. With `--agent`
  only the combined totals are printed.
- `--id ID` reports one session, wherever it ran; the start of the id is enough.
  `--include-children` adds its subagents, and lists each under the session with
  its model and tokens.
- `jobs --compare A B` puts the latest job saved under each name side by side.
  If they share sessions, it says whether their totals overlap, may overlap, or
  cover different times.

### Jobs: start and stop

**Nothing is saved automatically.** Only `job start`, `job stop`,
`sessions --save`, `jobs --recount` (which rewrites the saved reports and job
log, after backing them up), `prices --refresh` (once confirmed, or with `--yes`)
and [`migrate`](#coming-from-ai-usage) write anything. All other commands, including plain `ai-stat`, `sessions` and `jobs`
without `--recount`, write nothing of their own (the CLIs they run
[may](#privacy-and-read-only-guarantees)).

```sh
ai-stat job start "Fix login" ~/projects/app --allowance 500k
# ... work ...
ai-stat job stop
ai-stat jobs "Fix login"
```

- A job counts only the tokens recorded in its folder (default: the current one)
  or a folder inside it, between a start and the next stop. Nothing runs in
  between. Work outside that folder, such as a helper's in a sibling git
  worktree, is left out, except that a Grok session with several folders counts
  in full.
- Starting a stopped job again adds another stretch, so a job can span sittings
  and days. It keeps its folder. Without a name, `job stop` stops the only running
  job, or the one for the current folder.
- The report gives output and total tokens first, then input and cached, by tool
  and model, with each session's helpers listed under it.
- `--allowance` is a number of **output** tokens (`500000`, `500k`, `5M`). It is
  only reported, never enforced:
  `Allowance: used 320k of 500k output tokens, under by 180k`.
- The 5-hour limit and weekly limit readings are stored as they are at each start
  and stop. They are shown only by `jobs NAME -v` and `--json`, and nothing is
  calculated from them: they cover your whole plan, not just the job.
- Usage that a log records without a time is counted when its whole session lies
  inside a stretch. Otherwise it cannot be placed: it is left out and a warning
  says so.
- `job stop` also stores the stretch's totals, so they survive when a tool
  clears its old logs.

### When the counting rules change

A new version of ai-stat may count the same logs differently. Saved reports and
stopped jobs keep the figures they were stored with, and `jobs` says in one line
how many were counted with older rules. To count them again from the session
logs:

```sh
ai-stat jobs --recount --dry-run   # show what would change; writes nothing
ai-stat jobs --recount
```

A recount first copies `jobs.jsonl` and `job-log.jsonl` to timestamped backups
beside them. A saved report is recounted from the sessions it lists, and a
started job stretch by stretch.

A figure whose logs are gone, in part or in full, is kept. It is marked as
counted with older rules and possibly too high, since those rules counted a
session's work in other folders too. A job with some stretches counted again and
others kept is shown as partly recounted.

Some older saved reports do not record that they were saved with `--id`.
Where such a report would come out differently as a report of one session than as
a report of its folder, or it cannot be told how its sessions were chosen, its
figure is kept and the recount says why.

**Recount before the logs age out.** Claude Code deletes its session logs after a
retention period, set by `cleanupPeriodDays` in its settings (30 days by
default). Raise it to keep a longer history.

### What usage is valued at (API prices)

`jobs` always shows this, and `sessions` does with `--cost`, by model, with main
sessions and helpers apart:

```
Valued at API prices, not a charge · prices as of 2026-12-30 (built-in) · refresh with: ai-stat prices --refresh
Tool    Model               Main  Helpers  Valued at (API prices)  Source
Claude  claude-opus-5-6   $14.20        -                  $14.20  claude
Claude  claude-haiku-5-5   $0.62    $0.28                   $0.90  claude
TOTAL                     $14.82    $0.28                  $15.10
valued at $15.10 (API prices)
```

- It is an **estimate at API list prices in USD**, not a charge and not a share
  of a subscription.
- A **cost** is money actually paid, and appears only where the vendor reports
  one (Grok records it for API-key use): after the valued-at figure, as
  `· cost: $2.40 (reported by the vendor)`, and in a `Cost` column. A reported
  zero is shown.
- **Source** says where each figure is from: `claude` is Claude Code's own
  estimate, `table` the built-in price table, `refreshed` the prices you saved. A
  model with no price says `pricing not available`; another model's price is
  never used in its place.
- `-v` also compares Claude Code's estimate with the price table on the same
  usage.
- A `*` marks a minimum, as for token counts. A note says when a long-prompt rate
  may apply that the logs cannot settle.
- A saved job keeps the figures and price date from when it was saved. Jobs saved
  by older versions are priced from their totals. A stopped job's stored figures
  keep their price date too; where dates differ it says `mixed`.

`ai-stat prices` prints the price table, its date and its source.
`ai-stat prices --refresh` fetches current prices from
`openrouter.ai` (public, no key, needs `curl`), shows what changed and asks before
saving; `--yes` saves without asking, and without a terminal nothing is saved
unless it is given. It is the only time ai-stat itself uses the network.

### What the token counts mean

- "Cached" is cache reads plus cache writes. For Claude the two are also shown
  apart.
- A time range counts only tokens recorded inside it, so a session that crosses
  midnight is split between the days. Where a log holds only a total for the
  whole session (some Grok logs), it is counted whole and a warning says so.
- Forks and subagents often hold copies of earlier usage. Each request counts
  once.
- A warning appears if a log is damaged or the tool marked its usage incomplete.
- Claude Code makes some requests that leave no message in its logs, such as web
  search processing, titles and compaction. When it has written its session
  summary (`cost-state`), ai-stat includes the additional usage recorded there.
  Sessions that are still running, were interrupted, or were written by versions
  without that summary can be lower than what was really used (see the `*` below).
- That added usage is counted under the main session, not a subagent, and at the
  time given to the summary (usually when the session ended). A time range or job
  that cuts through the work before it may therefore count it differently. A job
  report reads the logs again, so it can include a summary written after
  `job stop` if the time given to it falls inside the job. Reports say how many
  tokens came from the summary.
- A session that used no tokens (canceled or empty) is in no total or session
  count. Reports say how many there were, and `--list` shows them as
  `no output`.
- A Claude session with no end summary after its last request (still running or
  interrupted, for example) is marked `*`, as are its subagents and every total
  that includes it: `* Session did not finish (no end summary); count is a
  minimum.` No correction is guessed. `--json` and `--agent` say
  `"estimated": true`.
- A forked Claude session (`--fork-session`) inherits its parent's usage. Its own
  figure (in `--list` and `--id`) includes what it inherited; totals count that
  once, so rows can add up to more than the total. You get a warning if the
  parent session, or its summary at the point of the fork, cannot be found, or if
  more than one summary could be that one. A stopped job keeps its fork figures
  when the parent's log is later removed. Forks made by a Claude Code version
  that records no fork link are not recognised.
- In `--by day`, usage with no time goes on a day only when just one is possible;
  otherwise it is shown as `undated`.
- "All time" reaches back only as far as the logs still exist. Claude Code keeps
  them for about 30 days by default. Saved jobs keep their totals after that.

## Output for agents

`--agent` prints one line of compact JSON, so that an AI agent spends few tokens
reading it.

Plan limits, grouped by account:

```
{"schemaVersion":1,"reserves":"none","accounts":[{"tool":"Claude","plan":"pro","billing":"sub","windows":[{"window":"5-hour","leftPercent":82,"resetsAt":"2026-12-29T23:12:00Z","minutesToReset":162,"windowMinutes":300,"pace":{"usedPercent":18,"elapsedPercent":46,"sparePoints":28}}]}]}
```

`minutesToReset` is the time until the reset and `windowMinutes` the window's
length. `pace` compares the share of the limit used with the share of the window
that has passed, as `--pace` does: `sparePoints` is one less the other, negative
when use is ahead of time. It is left out where `--pace` cannot say, and it is
not a prediction.

`reserves` is `none`, `set` (with `reservesFingerprint`, see
[reserves](#reserves-optional)) or `error`.

A window without `leftPercent` is unknown, not empty, and `"stale":true` marks an
old reading. A window with a `scope` limits one model or quota bucket. `billing`
is `sub`, `paid` or `unknown`. Warnings are in `warnings`, each with a `code`. The
exit code is 3 when no reading is usable.

`ai-stat jobs --agent` gives started and saved jobs the same way, without
computer names, folders, session ids or limit readings. Its `groups` list the
same jobs by tool, then billing, then model, so that past jobs can be compared:
for each, the job's name, its tokens (`input`, `output`, `cached`, and
`cacheRead` and `cacheWrite`, or `"cacheSplit":"unavailable"` where the logs do
not split all of `cached`), and what it is valued at (API prices) with the date of
those prices (`priceDates` lists the job's dates when that is `mixed`). A job
that used several models appears under each, with that model's share.

`billing` is `api_key` only where the vendor's charges for that model cover all of
its tokens in the job, and otherwise `unknown`. There is no subscription value,
because the logs do not show that a subscription covered some work: `unknown`
means it can't be told from the logs whether a subscription or an API key paid.
An `unknown` entry can have a
`billedUsd` that covers only part of its tokens. `chargeNotByModel` marks a
charge that cannot be split between models, such as one Grok figure for a turn
that used two.

`jobs --json` gives the same figures as `byModel` on each job, and
`jobs --json --grouped` prints only `{"schemaVersion":1,"groups":[…]}`. Jobs can
share sessions, so do not add them up.

Session totals by tool and model, with no per-session rows or prompts
(`ai-stat sessions --today --agent`):

```
{"schemaVersion":1,"since":"2026-12-29T05:00:00Z","until":"2026-12-29T20:30:00Z","totals":[{"tool":"Codex","model":"gpt-codex","sessions":1,"input":22000,"output":3500,"cached":310000,"total":335500}],"total":{"sessions":1,"input":22000,"output":3500,"cached":310000,"total":335500}}
```

`--agent` cannot be combined with `--json` or `--list`. With `--save` the report
is saved as usual. The full format is in
[docs/DESIGN.md](https://github.com/livi-live/ai-stat/blob/main/docs/DESIGN.md).

## Agent skill

[skill/ai-stat](https://github.com/livi-live/ai-stat/blob/main/skill/ai-stat/SKILL.md)
is a short skill that teaches an agent to use this tool, with a
[field reference](https://github.com/livi-live/ai-stat/blob/main/skill/ai-stat/REFERENCE.md)
beside it
that the agent reads when it needs one. The [recommended install](#recommended-install) sets it up. To
do it by hand, copy or symlink the `skill/ai-stat` folder into each tool's
user-level skills folder:

| Tool        | User-level skills folder               |
|-------------|----------------------------------------|
| Claude Code | `~/.claude/skills`                     |
| Codex       | `~/.agents/skills` or `~/.codex/skills` |
| Grok        | `~/.grok/skills` or `~/.agents/skills`  |

On Windows these are under `%USERPROFILE%`, and you can copy the folder instead
of making a symlink. Releases also carry the two files alone, as
`ai-stat-skill.md` and `ai-stat-skill-reference.md`; save them as
`ai-stat/SKILL.md` and `ai-stat/REFERENCE.md` in the skills folder.

## Time ranges

`--since` and `--until` accept:

| Value | Meaning |
|-------|---------|
| `"2026-12-29 13:00"`, `2026-12-29` | Your computer's local time |
| `today`, `yesterday` | From that day's midnight |
| `90m`, `3h`, `14d`, `2w` | That long before now |
| `2026-12-29T13:00:00Z`, `...-05:00` | ISO 8601 with a zone |

The default range is everything up to now. A date alone as `--until` includes that
whole day. `--today` starts the range at midnight. Only tokens recorded inside the
range are counted. To use another time zone, set
the `TZ` variable, for example `TZ=Europe/Paris ai-stat`.

## Extra accounts

The settings folder (`~/.config/ai-stat`, honoring `XDG_CONFIG_HOME`, or
`%APPDATA%\ai-stat` on Windows) holds three optional hand-written files:
`accounts.conf`, described here, `settings.conf` (see
[options for plan limits](#options-for-plan-limits)) and `config.toml` (see
[reserves](#reserves-optional)).

Add more accounts by hand in the accounts file:

| OS      | File                                  |
|---------|---------------------------------------|
| Linux   | `~/.config/ai-stat/accounts.conf` (honors `XDG_CONFIG_HOME`) |
| Windows | `%APPDATA%\ai-stat\accounts.conf`    |

One account per line: `<tool> <label> <folder>`.

```
# tool    label            folder
codex     work             ~/.codex-work
claude    "side project"   ~/.claude-side
```

- `tool` is `claude`, `codex` or `grok`.
- Quote a label that contains spaces. The folder is the rest of the line.
- `#` starts a comment. `~` means your home folder.
- Each account is its own labeled row, e.g. `Codex Plus (work)`, and its
  sessions are included in reports.
- Folders that do not exist are skipped silently. A line that cannot be read is
  reported with a `!!` warning.
- Listing the folder that is already active just labels that row.

`CLAUDE_CONFIG_DIR`, `CODEX_HOME` and `GROK_HOME` are followed automatically.
When one is set, it **replaces** the usual folder; list the usual one
(`claude main ~/.claude`) to see both. On Linux, the account selected in Omarchy's
account switcher is followed too.

## Coming from ai-usage

ai-stat was called `ai-usage`. If you have settings or saved jobs under that
name, ai-stat reads them where they are and says so on standard error. Commands
that save jobs or prices are refused until you copy them over:

```sh
ai-stat migrate --dry-run   # show what would be copied; writes nothing
ai-stat migrate
```

It copies the files in the `ai-usage` settings and data folders to `ai-stat`
folders beside them. The old files stay as a backup, and a file `ai-stat` already
has is never overwritten. Links are not copied; they are named so that you can
copy them yourself. Settings and saved jobs are handled apart, so each is
read from its old folder only while it has no `ai-stat` one.

The installer does not remove the old program or skill. Once you no longer need
them, delete `ai-usage` in `~/.local/bin` (Windows:
`%LOCALAPPDATA%\Programs\ai-usage`, and its `PATH` entry) and the `ai-usage`
folder or link in each `skills` folder, so that your agents see only one skill.

## Files it writes

The files below, and the copies `migrate` makes of your settings and saved jobs.

| What | Linux | Windows |
|------|-------|---------|
| Saved reports (only with `sessions --save`) | `~/.local/share/ai-stat/jobs.jsonl` | `%USERPROFILE%\.local\share\ai-stat\jobs.jsonl` |
| Started jobs (only with `job start` and `job stop`) | `~/.local/share/ai-stat/job-log.jsonl` | `%USERPROFILE%\.local\share\ai-stat\job-log.jsonl` |
| Saved prices (only with `prices --refresh`) | `~/.local/share/ai-stat/prices.json` | `%USERPROFILE%\.local\share\ai-stat\prices.json` |

The first two hold folders, session ids, token counts, what they are valued at
(API prices) and any cost a vendor reported, never prompts.
Saved reports also hold this computer's name, which `jobs --json` shows: check
before sharing that output.
`job-log.jsonl` also holds the limit readings, with the labels of extra accounts.
`prices.json` holds prices only; delete it to go back to the built-in ones.

ai-stat does not read, append to or save any of these three through a link, and
does not read a session log that is a link (a linked folder is fine). The one
exception: `jobs --recount` rewrites a linked report file or job log where it
points. On Linux, new ones are readable by your user only.

## No credentials or tokens

ai-stat never reads your login credentials or tokens. It only asks the vendor
CLIs you are signed in to, and reads the logs they keep.

So some data that other tools get by reading a token and calling the vendor
directly is not available here:

- Claude reset credits;
- Claude Cloud credits;
- Grok usage per product, and the Grok prepaid balance.

That is a deliberate trade-off.

## Privacy and read-only guarantees

ai-stat itself:

- never sends a prompt, and never starts or resumes a session;
- never opens a credential file or prints a token or key (for Grok it checks only
  that the login file is not empty);
- asks you nothing, except to confirm `prices --refresh` when run in a terminal
  without `--yes`;
- leaves nothing of its own running.

To get the numbers it runs the installed CLIs, which contact their providers as
they normally would. **Those CLIs may refresh or rewrite their own login files**,
write other files of their own, or update themselves. A helper a CLI starts may
keep running for a moment after ai-stat exits. ai-stat runs them from your home
folder, so the settings of the project you are in are not loaded.

`sessions --list` and `sessions --json` show about the first 60 characters of each
session's first prompt. Check them before sharing the output.

## Exit codes

| Code | Meaning |
|------|---------|
| 0 | Success. A failed limit query is reported in the output; with `--agent`, at least one reading is usable. |
| 1 | A mistake in `config.toml` (`reserves` only), no job by that name, `job start` or `job stop` not possible, no single session for `--id`, `--worktrees` failed, or a file or folder problem |
| 2 | Bad command line or time range |
| 3 | `--agent` or `--strict`: no usable limit reading (every limit query failed) |
| 4 | `--strict` only: a failed, stale or unclear reading, a restriction, a low window, or an `accounts.conf` or `config.toml` error |

## Building from source

Needs Rust 1.87 or newer ([rustup.rs](https://rustup.rs)).

```sh
cargo build --release     # binary: target/release/ai-stat (ai-stat.exe on Windows)
cargo test
cargo install --locked --path .    # installs to ~/.cargo/bin
```

[docs/DESIGN.md](https://github.com/livi-live/ai-stat/blob/main/docs/DESIGN.md)
has the rules the tool follows, and
[docs/CODE-TOUR.md](https://github.com/livi-live/ai-stat/blob/main/docs/CODE-TOUR.md)
is a guide to the code.

## License

[MIT](https://github.com/livi-live/ai-stat/blob/main/LICENSE).
