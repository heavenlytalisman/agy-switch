# One-line Windows installer for agy-switch:
#   irm https://raw.githubusercontent.com/heavenlytalisman/agy-switch/main/install.ps1 | iex
$ErrorActionPreference = 'Stop'

$repo = 'heavenlytalisman/agy-switch'
$release = Invoke-RestMethod "https://api.github.com/repos/$repo/releases/latest"
$asset = $release.assets | Where-Object { $_.name -eq 'agy-switch-Setup.exe' } | Select-Object -First 1
if (-not $asset) {
    throw "Could not find agy-switch-Setup.exe in latest release ($($release.tag_name))."
}

$tmp = Join-Path $env:TEMP "agy-switch-Setup-$($release.tag_name).exe"
Write-Host "Downloading agy-switch $($release.tag_name)..."
Invoke-WebRequest -Uri $asset.browser_download_url -OutFile $tmp

Write-Host "Installing agy-switch..."
$proc = Start-Process -FilePath $tmp -ArgumentList '/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART' -Wait -PassThru
Remove-Item $tmp -Force -ErrorAction SilentlyContinue
if ($proc.ExitCode -ne 0) {
    throw "Installer exited with code $($proc.ExitCode)."
}

Write-Host "agy-switch $($release.tag_name) installed. Launch it from your Start Menu."
