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
    $DestExe = Join-Path $InstallDir "yohaku.exe"
    Copy-Item -Force (Join-Path $Tmp "yohaku.exe") $DestExe

    $UserPath = [Environment]::GetEnvironmentVariable("Path", "User")
    $PathEntries = if ([string]::IsNullOrWhiteSpace($UserPath)) { @() } else { $UserPath -split ';' | Where-Object { -not [string]::IsNullOrWhiteSpace($_) } }
    if (-not ($PathEntries | Where-Object { $_ -eq $InstallDir })) {
        $NewUserPath = if ($PathEntries.Count -eq 0) { $InstallDir } else { ($PathEntries + $InstallDir) -join ';' }
        [Environment]::SetEnvironmentVariable("Path", $NewUserPath, "User")
    }
    if (-not (($env:Path -split ';') | Where-Object { $_ -eq $InstallDir })) {
        $env:Path = "$env:Path;$InstallDir"
    }

    Write-Host "Installed Yohaku to $DestExe"
    if (-not $env:YOHAKU_NO_SETUP -and [Environment]::UserInteractive -and -not [Console]::IsInputRedirected) {
        & $DestExe setup
    } else {
        Write-Host "Run 'yohaku setup' to configure your model, Telegram bot, and background service."
    }
} finally {
    Remove-Item -Recurse -Force -ErrorAction SilentlyContinue $Tmp
}
