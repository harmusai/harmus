# Harmus installer — Windows (PowerShell).
#
# Installs: the `harmus` CLI (TypeScript on Bun), the Rust binaries
# `harmus-core` and `harmus-tui` (the OpenTUI interface), and the bundled
# plugin SDK, into %USERPROFILE%\.harmus by default.
#
# Usage:
#   irm https://raw.githubusercontent.com/harmusai/harmus/main/install.ps1 | iex
#
# Options (set before invoking):
#   $env:HARMUS_REPO     git repo     (default: harmusai/harmus)
#   $env:HARMUS_TAG       tag/branch   (default: main)
#   $env:HARMUS_HOME      install root (default: ~\.harmus)
#   $env:HARMUS_SRC_DIR   existing checkout to build from
#   $env:HARMUS_SKIP_TUI  "1" to skip the TUI (and OpenTUI native setup)
#   $env:HARMUS_INSTALL_MODE  auto (default), prebuilt, or source
#   $env:HARMUS_VERSION       release version for prebuilt binaries

$ErrorActionPreference = "Stop"

$Repo = if ($env:HARMUS_REPO) { $env:HARMUS_REPO } else { "harmusai/harmus" }
$Tag = if ($env:HARMUS_TAG) { $env:HARMUS_TAG } else { "main" }
$HomeDir = if ($env:HARMUS_HOME) { $env:HARMUS_HOME } else { Join-Path $env:USERPROFILE ".harmus" }
$SrcExplicit = [bool]$env:HARMUS_SRC_DIR
$SrcDir = if ($SrcExplicit) { $env:HARMUS_SRC_DIR } else { Join-Path $HomeDir "src" }
$BinDir = Join-Path $HomeDir "bin"
$SkipTui = ($env:HARMUS_SKIP_TUI -eq "1")
$Mode = if ($env:HARMUS_INSTALL_MODE) { $env:HARMUS_INSTALL_MODE } else { "auto" }
if ($env:HARMUS_SRC_DIR -and -not $env:HARMUS_INSTALL_MODE) { $Mode = "source" }
$Version = if ($env:HARMUS_VERSION) { $env:HARMUS_VERSION } else { "" }

function Say($msg) { Write-Host "harmus: $msg" -ForegroundColor Cyan }
function Die($msg) { Write-Host "harmus: $msg" -ForegroundColor Red; exit 1 }

# Resolve the release before cloning so the launcher and binaries match.
if (-not $Version -and $Tag -match '^v(.+)$') { $Version = $Matches[1] }
if (-not $Version -and $Tag -eq "main" -and $Mode -ne "source") {
        try {
                $release = Invoke-RestMethod "https://api.github.com/repos/$Repo/releases/latest"
                if ($release.tag_name -match '^v?(.+)$') { $Version = $Matches[1] }
        } catch { }
}
if ($Tag -eq "main" -and $Version -and $Mode -ne "source") { $Tag = "v$Version" }

# --- 1. dependencies -------------------------------------------------------
if (-not (Get-Command git -ErrorAction SilentlyContinue)) { Die "git is required: https://git-scm.com/download/win" }

if (-not (Get-Command bun -ErrorAction SilentlyContinue)) {
	Say "installing Bun (the TypeScript runtime harmus runs on)…"
	irm bun.sh/install.ps1 | iex
	$env:Path = "$env:USERPROFILE\.bun\bin;" + $env:Path
}
if (-not (Get-Command bun -ErrorAction SilentlyContinue)) { Die "Bun did not install: https://bun.sh" }

function Install-Rust {
        if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
                Say "installing the Rust toolchain (for a source build)…"
                $rustup = Join-Path $env:TEMP "rustup-init.exe"
                Invoke-WebRequest https://win.rustup.rs/x86_64 -OutFile $rustup -UseBasicParsing
                & $rustup -y --profile minimal | Out-Null
                $env:Path = "$env:USERPROFILE\.cargo\bin;" + $env:Path
        }
        if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) { Die "Rust did not install: https://rustup.rs" }
}

# --- 2. sources ------------------------------------------------------------
if (-not (Test-Path (Join-Path $SrcDir "package.json"))) {
	Say "cloning $Repo ($Tag) to $SrcDir…"
	New-Item -ItemType Directory -Force -Path $HomeDir | Out-Null
	git clone --depth 1 --branch $Tag "https://github.com/$Repo.git" $SrcDir
	if (-not $?) { Die "git clone failed" }
} elseif (-not $SrcExplicit) {
        Say "updating existing checkout at $SrcDir…"
        git -C $SrcDir fetch --tags --quiet
        git -C $SrcDir checkout --quiet $Tag
        if (-not $?) { Die "could not check out $Tag in $SrcDir; commit or stash local changes, or set HARMUS_SRC_DIR" }
}

# --- 3. TypeScript layer ----------------------------------------------------
Say "installing TypeScript dependencies (bun install)…"
Push-Location $SrcDir
bun install
Pop-Location

# --- 4. binaries: prebuilt release, or source build -----------------------
New-Item -ItemType Directory -Force -Path $BinDir | Out-Null
$Prebuilt = $false
if ($Mode -ne "source" -and $Version) {
        $Asset = "harmus-$Version-windows-x64.tar.gz"
        $Url = "https://github.com/$Repo/releases/download/v$Version/$Asset"
        Say "downloading Harmus v$Version for windows-x64…"
        $Tmp = Join-Path $env:TEMP ("harmus-" + [guid]::NewGuid().ToString())
        New-Item -ItemType Directory -Force -Path $Tmp | Out-Null
        try {
                Invoke-WebRequest $Url -OutFile (Join-Path $Tmp $Asset) -UseBasicParsing
                Invoke-WebRequest "$Url.sha256" -OutFile (Join-Path $Tmp "$Asset.sha256") -UseBasicParsing
                $expected = (Get-Content (Join-Path $Tmp "$Asset.sha256") -TotalCount 1).Split()[0].ToLower()
                $actual = (Get-FileHash -Algorithm SHA256 (Join-Path $Tmp $Asset)).Hash.ToLower()
                if ($expected -ne $actual) { throw "checksum mismatch" }
                $Pkg = Join-Path $Tmp "pkg"
                New-Item -ItemType Directory -Force -Path $Pkg | Out-Null
                tar -xzf (Join-Path $Tmp $Asset) -C $Pkg
                if (-not $?) { throw "could not extract the archive" }
                Copy-Item (Join-Path $Pkg "harmus-core.exe") $BinDir -Force
                if ((-not $SkipTui) -and (Test-Path (Join-Path $Pkg "harmus-tui.exe"))) {
                        Copy-Item (Join-Path $Pkg "harmus-tui.exe") $BinDir -Force
                }
                $Prebuilt = $true
                Say "installed prebuilt binaries (checksum verified)."
        } catch {
                Say "prebuilt download unavailable ($($_.Exception.Message))."
                if ($Mode -eq "prebuilt") { Remove-Item $Tmp -Recurse -Force; Die "no verified prebuilt release for windows-x64 v$Version" }
                Say "falling back to a source build."
        } finally {
                Remove-Item $Tmp -Recurse -Force -ErrorAction SilentlyContinue
        }
}
if (-not $Prebuilt) {
        Install-Rust
        Say "building harmus-core (Rust, --locked)…"
        Push-Location (Join-Path $SrcDir "crates")
        cargo build --release --locked -p harmus-core
        if (-not $?) { Pop-Location; Die "cargo build harmus-core failed" }
        if (-not $SkipTui) {
                Say "fetching the OpenTUI native library and building harmus-tui…"
                $OpentuiVersion = "0.9.18"
                $LibDir = Join-Path $SrcDir "crates\opentui-native\lib"
                if (-not (Test-Path (Join-Path $LibDir "opentui.h"))) {
                        $zip = "opentui-native-v$OpentuiVersion-windows-x64.zip"
                        $url = "https://github.com/anomalyco/opentui/releases/download/v$OpentuiVersion/$zip"
                        New-Item -ItemType Directory -Force -Path $LibDir | Out-Null
                        Invoke-WebRequest $url -OutFile "$env:TEMP\$zip" -UseBasicParsing
                        Expand-Archive "$env:TEMP\$zip" -DestinationPath $LibDir -Force
                        Remove-Item "$env:TEMP\$zip"
                }
                $env:OPENTUI_LIB_DIR = $LibDir
                cargo build --release --locked -p harmus-tui
                if ($?) {
                        Say "harmus-tui built (OpenTUI interface)."
                        Copy-Item (Join-Path $SrcDir "crates\target\release\harmus-tui.exe") $BinDir -Force
                } else {
                        Say "harmus-tui build failed — continuing without the TUI (harmus ask still works)."
                }
        }
        Copy-Item (Join-Path $SrcDir "crates\target\release\harmus-core.exe") $BinDir -Force
        Pop-Location
}

# The `harmus` launcher: Bun runs the TypeScript CLI from the checkout.
$launcher = Join-Path $BinDir "harmus.cmd"
@"
@echo off
rem Harmus CLI launcher — created by install.ps1
set HARMUS_BIN_DIR=$BinDir
set HARMUS_REPO_DIR=$SrcDir
bun "$SrcDir\packages\harmus\src\bin.ts" %*
"@ | Set-Content $launcher -Encoding ASCII

# --- 7. PATH ---------------------------------------------------------------
$userPath = [Environment]::GetEnvironmentVariable("Path", "User")
if ($userPath -notlike "*$BinDir*") {
	[Environment]::SetEnvironmentVariable("Path", "$BinDir;" + $userPath, "User")
	Say "added $BinDir to your user PATH (open a new terminal to pick it up)."
}

# --- 8. done ---------------------------------------------------------------
Say "installed."
Write-Host ""
Write-Host "  harmus      $launcher"
Write-Host "  harmus-core $BinDir\harmus-core.exe"
if (Test-Path (Join-Path $BinDir "harmus-tui.exe")) { Write-Host "  harmus-tui  $BinDir\harmus-tui.exe (OpenTUI interface)" }
Write-Host ""
Write-Host "next steps:"
Write-Host "  1. harmus models            # pick a model (API key or local runtime)"
Write-Host "  2. harmus init              # scaffold .harmus, harmus.md, .harmusignore"
Write-Host "  3. harmus                   # the interactive TUI — or harmus ask '...'"
Write-Host "  docs: docs\ in the repo · https://github.com/$Repo"
Write-Host ""
Say "Harmus"
