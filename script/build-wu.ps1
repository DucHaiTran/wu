# Builds Wu locally in a visible window and shows how long the build takes.
#   fast:   release-fast wu.exe + cli.exe, the 3 newest kept in <builds>\fast
#   stable: the Wu-x86_64.exe installer, kept as <builds>\Wu-Stable-<version>.exe
#   dev:    the Wu-Dev-x86_64.exe installer, kept as <builds>\Wu-Dev-<version>.exe
# <builds> is the wu-builds folder next to this repository, or $env:WU_INSTALLER_ARCHIVE_DIR.
# Start it with: Start-Process pwsh -ArgumentList '-NoProfile','-NoExit','-File','script\build-wu.ps1','-Channel','stable'
# -Jobs sets how many crates compile at once; fewer is slower but needs less memory.
param(
  [ValidateSet('fast', 'stable', 'dev')][string]$Channel = 'fast',
  [ValidateRange(1, 64)][int]$Jobs = 3
)

$workspace = (Resolve-Path "$PSScriptRoot\..").Path
$parent = Split-Path $workspace -Parent
$buildsDir = if ($env:WU_INSTALLER_ARCHIVE_DIR) { $env:WU_INSTALLER_ARCHIVE_DIR } else { Join-Path $parent "wu-builds" }
# Temporary files go next to the repository rather than on C:, which has little free space here.
$tempDir = Join-Path $parent "wu-build-tmp"
$doneFile = Join-Path $tempDir "build.done"
$logFile = Join-Path $tempDir "build.log"

New-Item -ItemType Directory -Force $tempDir | Out-Null
Remove-Item $doneFile, $logFile -ErrorAction SilentlyContinue
$env:TEMP = $tempDir; $env:TMP = $tempDir
$cmakeDir = "C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\Common7\IDE\CommonExtensions\Microsoft\CMake\CMake\bin"
if (Test-Path $cmakeDir) { $env:PATH = "$cmakeDir;$env:PATH" }
# More parallel rustc processes ran the build machine out of memory.
$env:CARGO_BUILD_JOBS = "$Jobs"
Set-Location $workspace

if ($Channel -eq 'fast') {
  $titlePrefix = "Wu build (Fast R)"
  $env:CARGO_PROFILE_RELEASE_FAST_DEBUG = "line-tables-only"
  $command = "cargo"
  $arguments = @("build", "--profile", "release-fast", "-p", "wu", "-p", "cli")
} else {
  $titlePrefix = "Wu build ($Channel installer)"
  $command = "pwsh"
  $arguments = @("-NoProfile", "-File", "$workspace\script\bundle-windows.ps1", "-Channel", $Channel, "-NoLto", "-SkipRemoteServer")
}

function Format-Elapsed([TimeSpan]$elapsed) {
  if ($elapsed.TotalHours -ge 1) { "{0}h {1:00}m {2:00}s" -f [int][Math]::Floor($elapsed.TotalHours), $elapsed.Minutes, $elapsed.Seconds }
  else { "{0}m {1:00}s" -f $elapsed.Minutes, $elapsed.Seconds }
}

$started = Get-Date
Write-Host "$titlePrefix started at $($started.ToString('HH:mm:ss'))"

# Cargo draws its progress bar on the console's last line, so the running time goes in the
# window title (also shown when hovering the taskbar) instead of being printed over it.
function Invoke-Build([string]$redirectTo) {
  $options = @{
    FilePath = $command; ArgumentList = $arguments; WorkingDirectory = $workspace
    NoNewWindow = $true; PassThru = $true
  }
  if ($redirectTo) {
    $options.RedirectStandardOutput = "$redirectTo.out"
    $options.RedirectStandardError = $redirectTo
  }
  $process = Start-Process @options
  # Without holding the handle, ExitCode can come back empty once the process has exited.
  $null = $process.Handle
  while (-not $process.WaitForExit(1000)) {
    $Host.UI.RawUI.WindowTitle = "$titlePrefix - $(Format-Elapsed ((Get-Date) - $started))"
  }
  $process.WaitForExit()
  if ($redirectTo -and (Test-Path "$redirectTo.out")) {
    Get-Content "$redirectTo.out" | Add-Content $redirectTo
    Remove-Item "$redirectTo.out"
  }
  $process.ExitCode
}

$b = Invoke-Build $null
if ($b -ne 0) {
  Write-Host "`nThe build stopped with code $b after $(Format-Elapsed ((Get-Date) - $started)). Running it again into $logFile ..."
  # Cargo's progress bar needs the console, so errors are only kept in a log when re-running,
  # which reaches the same errors quickly.
  $b = Invoke-Build $logFile
}

$version = (Select-String -Path crates\wu\Cargo.toml -Pattern '^version = "(.*)"' | Select-Object -First 1).Matches.Groups[1].Value
if ($b -eq 0 -and $Channel -eq 'fast') {
  # Keep this build next to the previous ones, so an older one can still be run; only the 3 newest are kept.
  # Wu finds a CLI renamed in the same way as itself (Wu-Fast-R-1.5.2.exe with Cli-Fast-R-1.5.2.exe).
  $commit = (git rev-parse --short HEAD).Trim()
  if (git status --porcelain --untracked-files=no) { $commit = "$commit-dirty" }
  $fastDir = Join-Path $buildsDir "fast"
  $keep = Join-Path $fastDir "$version-$(Get-Date -Format 'yyyyMMdd-HHmm')-$commit"
  New-Item -ItemType Directory -Force $keep | Out-Null
  Copy-Item target\release-fast\wu.exe (Join-Path $keep "Wu-Fast-R-$version.exe")
  Copy-Item target\release-fast\cli.exe (Join-Path $keep "Cli-Fast-R-$version.exe")
  Write-Host "`nKept this build at $keep"
  Get-ChildItem $fastDir -Directory | Sort-Object CreationTime -Descending | Select-Object -Skip 3 | ForEach-Object {
    Write-Host "Removing the older build $($_.FullName)"
    Remove-Item $_.FullName -Recurse -Force
  }
}

$finished = Get-Date
$total = Format-Elapsed ($finished - $started)
$result = if ($b -eq 0) { "succeeded" } else { "FAILED (code $b)" }
$Host.UI.RawUI.WindowTitle = "$titlePrefix - $result in $total"
"build: $b time: $total channel: $Channel version: $version" | Out-File $doneFile
Write-Host "`n=== $titlePrefix $result in $total (started $($started.ToString('HH:mm:ss')), finished $($finished.ToString('HH:mm:ss'))). You can close this window. ==="
