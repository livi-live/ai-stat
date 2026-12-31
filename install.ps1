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
