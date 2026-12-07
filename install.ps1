# Yohaku 1-line installer for Windows (PowerShell)
# Usage: irm https://raw.githubusercontent.com/veerupandey/yohaku/main/install.ps1 | iex
$ErrorActionPreference = "Stop"

$Repo = if ($env:YOHAKU_REPO) { $env:YOHAKU_REPO } else { "veerupandey/yohaku" }
$InstallDir = if ($env:YOHAKU_INSTALL_DIR) { $env:YOHAKU_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA "yohaku\bin" }
$Asset = "yohaku-windows-x86_64.zip"
$Url = "https://github.com/$Repo/releases/latest/download/$Asset"
$ShaUrl = "$Url.sha256"

$Tmp = Join-Path ([System.IO.Path]::GetTempPath()) ("yohaku-" + [System.Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Force -Path $Tmp | Out-Null

try {
    $ZipPath = Join-Path $Tmp $Asset
    Write-Host "Downloading $Asset..."
    Invoke-WebRequest -Uri $Url -OutFile $ZipPath -UseBasicParsing

    try {
        $Expected = ((Invoke-WebRequest -Uri $ShaUrl -UseBasicParsing).Content.Trim() -split '\s+')[0].ToLower()
        $Actual = (Get-FileHash -Algorithm SHA256 -Path $ZipPath).Hash.ToLower()
        if ($Expected -ne $Actual) { throw "Checksum mismatch!" }
    } catch {
        if ($_.Exception.Message -eq "Checksum mismatch!") { throw }
    }

    New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
    Expand-Archive -Path $ZipPath -DestinationPath $Tmp -Force
    Copy-Item -Force (Join-Path $Tmp "yohaku.exe") (Join-Path $InstallDir "yohaku.exe")

    $UserPath = [Environment]::GetEnvironmentVariable("Path", "User")
    if (-not ($UserPath -split ';' | Where-Object { $_ -eq $InstallDir })) {
        [Environment]::SetEnvironmentVariable("Path", "$UserPath;$InstallDir", "User")
        $env:Path = "$env:Path;$InstallDir"
    }

    Write-Host "Installed Yohaku to $(Join-Path $InstallDir 'yohaku.exe')"
    Write-Host "Run 'yohaku setup' to configure your model, Telegram bot, and background service."
} finally {
    Remove-Item -Recurse -Force -ErrorAction SilentlyContinue $Tmp
}
