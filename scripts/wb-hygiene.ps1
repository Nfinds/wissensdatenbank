<#
.SYNOPSIS
  Knowledge base hygiene engine for `wb` (Audit, Bankruptcy reset, AutoHygiene).
.DESCRIPTION
  Automates vault lifecycle maintenance without deleting knowledge:
  - Audit: Read-only health report (project states, open flags, aging overview bullets, large topic counts).
  - Bankruptcy: One-time backlog reset (inactive/untagged projects > InactiveDays -> paused; pinned projects protected).
  - AutoHygiene: Safe background run with idle guard (auto-pause > InactiveDays, auto-supersede flags > FlagExpireDays,
    auto-expire volatility:high notes, wb sync, and optional Git commit).
.EXAMPLE
  pwsh -File scripts/wb-hygiene.ps1 -Vault ~/notes -Mode Audit
  pwsh -File scripts/wb-hygiene.ps1 -Vault ~/notes -Mode Bankruptcy -DryRun
  pwsh -File scripts/wb-hygiene.ps1 -Vault ~/notes -Mode AutoHygiene -Force
#>
[CmdletBinding()]
param(
  [ValidateSet('Audit', 'Bankruptcy', 'AutoHygiene')]
  [string]$Mode = 'Audit',
  [string]$Vault = $env:WB_VAULT,
  [int]$InactiveDays = 45,
  [int]$FlagExpireDays = 30,
  [int]$HighVolDays = 30,
  [int]$IdleMinutes = 5,
  [string[]]$PinnedProjects = @(),
  [switch]$DryRun,
  [switch]$Force
)

$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8

if ([string]::IsNullOrWhiteSpace($Vault)) {
  throw 'Specify -Vault <path> or set the WB_VAULT environment variable.'
}
$Vault = (Resolve-Path -LiteralPath $Vault).ProviderPath.TrimEnd('\', '/')
$Today = Get-Date
$TodayStr = $Today.ToString('yyyy-MM-dd')

function Parse-Frontmatter {
  param([string]$Text)
  $res = [ordered]@{ HasFm = $false; Map = @{}; RawFm = ''; Body = $Text }
  if ($Text -match "(?s)\A---\r?\n(.*?)\r?\n---\r?\n?(.*)\z") {
    $res.HasFm = $true
    $res.RawFm = $Matches[1]
    $res.Body = $Matches[2]
    foreach ($line in ($Matches[1] -split "\r?\n")) {
      if ($line -match '^\s*([A-Za-z0-9_-]+)\s*:\s*(.*)$') {
        $k = $Matches[1].Trim()
        $v = $Matches[2].Trim().Trim('"').Trim("'")
        $res.Map[$k] = $v
      }
    }
  }
  return $res
}

function Set-FrontmatterKey {
  param([string]$FilePath, [hashtable]$Updates, [string[]]$RemoveKeys = @())
  $raw = [System.IO.File]::ReadAllText($FilePath, [System.Text.Encoding]::UTF8)
  $nl = if ($raw.Contains("`r`n")) { "`r`n" } else { "`n" }
  if ($raw -notmatch "(?s)\A---\r?\n(.*?)\r?\n---\r?\n?(.*)\z") {
    return $false
  }
  $fmLines = New-Object System.Collections.Generic.List[string]
  foreach ($l in ($Matches[1] -split "\r?\n")) { [void]$fmLines.Add($l) }
  $body = $Matches[2]
  $changed = $false

  foreach ($rk in $RemoveKeys) {
    for ($i = $fmLines.Count - 1; $i -ge 0; $i--) {
      if ($fmLines[$i] -match "^\s*$([regex]::Escape($rk))\s*:") {
        $fmLines.RemoveAt($i)
        $changed = $true
      }
    }
  }
  foreach ($k in $Updates.Keys) {
    $val = $Updates[$k]
    $newLine = "${k}: ${val}"
    $found = $false
    for ($i = 0; $i -lt $fmLines.Count; $i++) {
      if ($fmLines[$i] -match "^\s*$([regex]::Escape($k))\s*:") {
        if ($fmLines[$i] -ne $newLine) {
          $fmLines[$i] = $newLine
          $changed = $true
        }
        $found = $true
        break
      }
    }
    if (-not $found) {
      [void]$fmLines.Add($newLine)
      $changed = $true
    }
  }
  if ($changed -and -not $DryRun) {
    $out = "---$nl" + ($fmLines -join $nl) + "$nl---$nl" + $body
    $utf8NoBom = New-Object System.Text.UTF8Encoding($false)
    [System.IO.File]::WriteAllText($FilePath, $out, $utf8NoBom)
  }
  return $changed
}

function Try-ParseDate {
  param([string]$s)
  if ([string]::IsNullOrWhiteSpace($s)) { return $null }
  if ($s -match '(\d{4}-\d{2}-\d{2})') {
    try { return [datetime]::ParseExact($Matches[1], 'yyyy-MM-dd', $null) } catch { return $null }
  }
  return $null
}

# Idle guard for AutoHygiene (prevents races with active agent sessions)
if ($Mode -eq 'AutoHygiene' -and -not $Force) {
  $gitLock = Join-Path $Vault '.git\index.lock'
  if (Test-Path -LiteralPath $gitLock) {
    Write-Output 'SKIP: .git/index.lock present (active Git operation).'
    exit 0
  }
  $cutoff = $Today.AddMinutes(-$IdleMinutes)
  $recent = Get-ChildItem -LiteralPath $Vault -Recurse -File -Filter '*.md' -ErrorAction SilentlyContinue |
    Where-Object { $_.FullName -notlike "$Vault\.wb*" -and $_.LastWriteTime -gt $cutoff } |
    Select-Object -First 1
  if ($recent) {
    Write-Output "SKIP: vault was modified within the last $IdleMinutes min ($($recent.Name))."
    exit 0
  }
}

$projectsDir = Join-Path $Vault 'Projects'
if (-not (Test-Path -LiteralPath $projectsDir)) {
  throw "Projects folder not found: $projectsDir"
}
$projectDirs = Get-ChildItem -LiteralPath $projectsDir -Directory | Sort-Object Name

$stats = [ordered]@{
  ProjectsTotal = $projectDirs.Count
  Active = 0; Paused = 0; Done = 0; Superseded = 0; NoStatus = 0; Pinned = 0
  AutoPaused = New-Object System.Collections.Generic.List[string]
  PinnedAdded = New-Object System.Collections.Generic.List[string]
  AutoSuperseded = New-Object System.Collections.Generic.List[string]
  AutoQuarantined = New-Object System.Collections.Generic.List[string]
  FlaggedOpen = New-Object System.Collections.Generic.List[string]
  OldBullets = New-Object System.Collections.Generic.List[string]
  ManyTopics = New-Object System.Collections.Generic.List[string]
}

foreach ($dir in $projectDirs) {
  $pName = $dir.Name
  $overviewPath = Join-Path $dir.FullName '00 Overview.md'
  if (-not (Test-Path -LiteralPath $overviewPath)) { continue }

  $mdFiles = Get-ChildItem -LiteralPath $dir.FullName -Filter '*.md' -File
  $topicCount = ($mdFiles | Where-Object { $_.Name -ne '00 Overview.md' }).Count

  $ovRaw = [System.IO.File]::ReadAllText($overviewPath, [System.Text.Encoding]::UTF8)
  $ovFm = Parse-Frontmatter $ovRaw
  $status = ($ovFm.Map['status'] + '').ToLowerInvariant()
  $isPinned = ($ovFm.Map['pinned'] -eq 'true') -or ($PinnedProjects -contains $pName)

  # Most recent activity: checked_on first, file mtime as fallback
  $latestChecked = $null
  $latestMtime = $dir.LastWriteTime
  foreach ($f in $mdFiles) {
    $raw = [System.IO.File]::ReadAllText($f.FullName, [System.Text.Encoding]::UTF8)
    $fm = Parse-Frontmatter $raw
    $d = Try-ParseDate $fm.Map['checked_on']
    if ($d -and (-not $latestChecked -or $d -gt $latestChecked)) { $latestChecked = $d }
    if ($f.LastWriteTime -gt $latestMtime) { $latestMtime = $f.LastWriteTime }

    $rel = $f.FullName.Substring($Vault.Length + 1).Replace('\', '/')
    $nStatus = ($fm.Map['status'] + '').ToLowerInvariant()
    if ($nStatus -ne 'superseded') {
      $flagDate = Try-ParseDate $fm.Map['flagged_stale']
      if ($flagDate) {
        $age = [int]($Today - $flagDate).TotalDays
        if ($Mode -eq 'AutoHygiene' -and $age -ge $FlagExpireDays) {
          if (Set-FrontmatterKey -FilePath $f.FullName -Updates @{ status = 'superseded' } -RemoveKeys @('flagged_stale', 'state')) {
            [void]$stats.AutoSuperseded.Add("$rel (${age}d)")
          }
        } else {
          [void]$stats.FlaggedOpen.Add("$rel (${age}d): $($fm.Map['flagged_reason'])")
        }
      }

      $vol = ($fm.Map['volatility'] + '').ToLowerInvariant()
      $exp = Try-ParseDate $fm.Map['expires_on']
      $checked = Try-ParseDate $fm.Map['checked_on']
      $expired = ($exp -and $Today -gt $exp) -or ($vol -eq 'high' -and $checked -and ($Today - $checked).TotalDays -gt $HighVolDays)
      if ($expired -and $Mode -eq 'AutoHygiene') {
        if (Set-FrontmatterKey -FilePath $f.FullName -Updates @{ status = 'superseded'; flagged_reason = 'auto-expired volatility:high' }) {
          [void]$stats.AutoQuarantined.Add($rel)
        }
      }
    }
  }

  $latest = if ($latestChecked) { $latestChecked } else { $latestMtime }
  $inactiveAge = [int]($Today - $latest).TotalDays

  if (($Mode -eq 'Bankruptcy' -or $Mode -eq 'AutoHygiene') -and ($PinnedProjects -contains $pName) -and ($ovFm.Map['pinned'] -ne 'true')) {
    $upd = @{ pinned = 'true' }
    if ([string]::IsNullOrWhiteSpace($status)) { $upd['status'] = 'active'; $status = 'active' }
    if (Set-FrontmatterKey -FilePath $overviewPath -Updates $upd) {
      [void]$stats.PinnedAdded.Add($pName)
    }
    $isPinned = $true
  }

  if (($Mode -eq 'Bankruptcy' -or $Mode -eq 'AutoHygiene') -and -not $isPinned) {
    if ([string]::IsNullOrWhiteSpace($status)) {
      if ($inactiveAge -gt $InactiveDays) {
        if (Set-FrontmatterKey -FilePath $overviewPath -Updates @{ status = 'paused' }) {
          [void]$stats.AutoPaused.Add("$pName (${inactiveAge}d)")
          $status = 'paused'
        }
      } elseif ($Mode -eq 'Bankruptcy') {
        if (Set-FrontmatterKey -FilePath $overviewPath -Updates @{ status = 'active' }) {
          $status = 'active'
        }
      }
    } elseif ($status -eq 'active' -and $inactiveAge -gt $InactiveDays) {
      if (Set-FrontmatterKey -FilePath $overviewPath -Updates @{ status = 'paused' }) {
        [void]$stats.AutoPaused.Add("$pName (${inactiveAge}d)")
        $status = 'paused'
      }
    }
  }

  switch ($status) {
    'active' { $stats.Active++ }
    'paused' { $stats.Paused++ }
    'done' { $stats.Done++ }
    'superseded' { $stats.Superseded++ }
    default { $stats.NoStatus++ }
  }
  if ($isPinned) { $stats.Pinned++ }

  if ($status -eq 'active') {
    if ($topicCount -gt 25) {
      [void]$stats.ManyTopics.Add("$pName ($topicCount topics)")
    }
    $inTracked = $false
    $lineNo = 0
    foreach ($line in ($ovRaw -split "\r?\n")) {
      $lineNo++
      if ($line -match '^##\s+(Status|Stand|Open|Offen|Offene Punkte)\b') { $inTracked = $true; continue }
      if ($line -match '^##\s+') { $inTracked = $false; continue }
      if ($inTracked -and $line -match '^-\s+\[(\d{4}-\d{2}-\d{2})\]') {
        $bd = Try-ParseDate $Matches[1]
        if ($bd -and ($Today - $bd).TotalDays -gt $InactiveDays) {
          $age = [int]($Today - $bd).TotalDays
          [void]$stats.OldBullets.Add("Projects/$pName/00 Overview L${lineNo} (${age}d)")
        }
      }
    }
  }
}

Write-Output "=== wb-hygiene ($Mode$(if ($DryRun) { ' DRY-RUN' })) — $TodayStr ==="
Write-Output "Projects: $($stats.ProjectsTotal) | active=$($stats.Active) (pinned=$($stats.Pinned)) paused=$($stats.Paused) done=$($stats.Done) superseded=$($stats.Superseded) untagged=$($stats.NoStatus)"
if ($stats.PinnedAdded.Count -gt 0)     { Write-Output "Pinned ($($stats.PinnedAdded.Count)): $($stats.PinnedAdded -join ', ')" }
if ($stats.AutoPaused.Count -gt 0)      { Write-Output "Auto-paused ($($stats.AutoPaused.Count)): $($stats.AutoPaused -join ', ')" }
if ($stats.AutoSuperseded.Count -gt 0)  { Write-Output "Auto-superseded ($($stats.AutoSuperseded.Count)): $($stats.AutoSuperseded -join ', ')" }
if ($stats.AutoQuarantined.Count -gt 0) { Write-Output "Auto-expired ($($stats.AutoQuarantined.Count)): $($stats.AutoQuarantined -join ', ')" }
if ($stats.FlaggedOpen.Count -gt 0)     { Write-Output "Open flags ($($stats.FlaggedOpen.Count)): $($stats.FlaggedOpen -join '; ')" }
if ($stats.OldBullets.Count -gt 0)      { Write-Output "Aging overview bullets >${InactiveDays}d ($($stats.OldBullets.Count)): $($stats.OldBullets -join ', ')" }
if ($stats.ManyTopics.Count -gt 0)      { Write-Output "Consider consolidating >25 topics ($($stats.ManyTopics.Count)): $($stats.ManyTopics -join ', ')" }

$totalChanged = $stats.PinnedAdded.Count + $stats.AutoPaused.Count + $stats.AutoSuperseded.Count + $stats.AutoQuarantined.Count
if ($Mode -ne 'Audit' -and -not $DryRun -and $totalChanged -gt 0) {
  & wb --vault $Vault sync | Out-Null
  if (Test-Path -LiteralPath (Join-Path $Vault '.git')) {
    $msg = "chore(wb): $Mode ($TodayStr) - paused=$($stats.AutoPaused.Count) pinned=$($stats.PinnedAdded.Count) superseded=$($stats.AutoSuperseded.Count)"
    & git -C $Vault add -A Projects/ | Out-Null
    & git -C $Vault commit -m $msg | Out-Null
    Write-Output "Git commit: $msg"
  }
}
