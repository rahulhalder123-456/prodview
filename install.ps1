param(
  [string]$Repo = $env:PRODVIEW_REPO,
  [string]$InstallDir = "$env:LOCALAPPDATA\Programs\prodview\bin"
)
$ErrorActionPreference = "Stop"

if (-not $Repo) {
  Write-Host "Building prodview from source..."
  if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    throw "cargo not found. Install Rust from https://rustup.rs"
  }
  cargo install --path $PSScriptRoot --locked
  exit 0
}

$Asset = "prodview-windows-x86_64.zip"
$BaseUrl = "https://github.com/$Repo/releases/latest/download"
$Tmp = Join-Path $env:TEMP ("prodview-install-" + [guid]::NewGuid())
New-Item -ItemType Directory -Path $Tmp | Out-Null
try {
  $ArchivePath = Join-Path $Tmp $Asset
  $SumPath = Join-Path $Tmp "$Asset.sha256"
  Write-Host "Downloading $BaseUrl/$Asset..."
  Invoke-WebRequest -Uri "$BaseUrl/$Asset" -OutFile $ArchivePath
  Invoke-WebRequest -Uri "$BaseUrl/$Asset.sha256" -OutFile $SumPath

  $Expected = ((Get-Content -Raw $SumPath).Trim() -split '\s+')[0].ToLowerInvariant()
  $Actual = (Get-FileHash -Algorithm SHA256 $ArchivePath).Hash.ToLowerInvariant()
  if (-not $Expected -or $Actual -ne $Expected) {
    throw "SHA-256 checksum mismatch for $Asset (expected $Expected, got $Actual)"
  }
  Write-Host "Verified SHA-256: $Actual"

  Expand-Archive -Path $ArchivePath -DestinationPath $Tmp
  New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null
  Copy-Item (Join-Path $Tmp "prodview.exe") (Join-Path $InstallDir "prodview.exe") -Force
  $UserPath = [Environment]::GetEnvironmentVariable("Path", "User")
  if ($UserPath -notlike "*$InstallDir*") {
    [Environment]::SetEnvironmentVariable("Path", "$UserPath;$InstallDir", "User")
    Write-Host "Added $InstallDir to user PATH (restart your terminal)."
  }
  Write-Host "Installed prodview to $InstallDir\prodview.exe"
  Write-Host "Run 'prodview doctor' to verify Docker and ports."
} finally {
  Remove-Item -Recurse -Force $Tmp -ErrorAction SilentlyContinue
}
