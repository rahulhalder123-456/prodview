param(
  [string]$BinPath = "c:\Users\Rahul Halder\Desktop\prodview\bin\prodview.exe",
  [string]$OutDir = "c:\Users\Rahul Halder\Desktop\prodview\dist"
)
$ErrorActionPreference = "Stop"
$Root = Split-Path -Parent $PSScriptRoot
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
$Asset = "prodview-windows-x86_64.zip"
$Archive = Join-Path $OutDir $Asset
if (Test-Path $Archive) { Remove-Item -Force $Archive }
Compress-Archive -Path $BinPath, (Join-Path $Root "LICENSE"), (Join-Path $Root "README.md") -DestinationPath $Archive
$Hash = (Get-FileHash -Algorithm SHA256 $Archive).Hash.ToLowerInvariant()
"$Hash  $Asset" | Out-File -Encoding ascii (Join-Path $OutDir "$Asset.sha256")
Write-Host "Packaged $Archive ($Hash)"
