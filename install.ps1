# Yohaku 1-line installer & guided setup for Windows (PowerShell)
# Usage: irm https://raw.githubusercontent.com/veerupandey/yohaku/main/install.ps1 | iex
# Re-run a single step: .\install.ps1 -Only telegram
param(
    [string[]]$Only = @(),
    [switch]$NoDownload,
    [switch]$Force,
    [switch]$NoSetup
)

$ErrorActionPreference = "Stop"

$Repo = if ($env:YOHAKU_REPO) { $env:YOHAKU_REPO } else { "veerupandey/yohaku" }
$InstallDir = if ($env:YOHAKU_INSTALL_DIR) { $env:YOHAKU_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA "yohaku\bin" }
$ConfigDir = if ($env:YOHAKU_CONFIG_DIR) { $env:YOHAKU_CONFIG_DIR } else { Join-Path $env:APPDATA "yohaku" }
$StateDir = if ($env:YOHAKU_STATE_DIR) { $env:YOHAKU_STATE_DIR } else { Join-Path $env:LOCALAPPDATA "yohaku" }
$ConfigFile = Join-Path $ConfigDir "config.env"
$TgApiBase = if ($env:TELEGRAM_API_BASE) { $env:TELEGRAM_API_BASE.TrimEnd('/') } else { "https://api.telegram.org" }

$SelectedSections = @()
foreach ($item in $Only) {
    foreach ($part in ($item -split ',')) {
        $s = $part.Trim().ToLower()
        if ($s) {
            if ($s -notin @("model", "telegram", "browser", "handoff", "service")) {
                throw "Unknown section for -Only: '$s' (expected: model, telegram, browser, handoff, service)"
            }
            $SelectedSections += $s
        }
    }
}

$script:ConfigChanged = $false

function Test-WantSection([string]$Name) {
    if ($SelectedSections.Count -eq 0) { return $true }
    return ($SelectedSections -contains $Name)
}

function Read-PromptLine([string]$Label) {
    Write-Host -NoNewline $Label
    $val = Read-Host
    if ($null -eq $val) { return "" }
    return $val.Trim()
}

function Read-PromptRequired([string]$Label) {
    while ($true) {
        $v = Read-PromptLine $Label
        if ($v) { return $v }
    }
}

function Read-PromptHidden([string]$Label) {
    Write-Host -NoNewline $Label
    $sec = Read-Host -AsSecureString
    if ($null -eq $sec) { return "" }
    $bstr = [Runtime.InteropServices.Marshal]::SecureStringToBSTR($sec)
    try {
        $plain = [Runtime.InteropServices.Marshal]::PtrToStringAuto($bstr)
        if ($null -eq $plain) { return "" }
        return $plain.Trim()
    } finally {
        [Runtime.InteropServices.Marshal]::ZeroFreeBSTR($bstr)
    }
}

function Read-YesDefault([string]$Label) {
    $ans = (Read-PromptLine $Label).ToLower()
    return ($ans -ne "n" -and $ans -ne "no")
}

function Read-NoDefault([string]$Label) {
    $ans = (Read-PromptLine $Label).ToLower()
    return ($ans -eq "y" -or $ans -eq "yes")
}

# --- Non-destructive config.env helpers ---

function Get-CfgValue([string]$Key) {
    if (-not (Test-Path $ConfigFile)) { return "" }
    $result = ""
    foreach ($line in (Get-Content -Path $ConfigFile -ErrorAction SilentlyContinue)) {
        if ($null -eq $line) { continue }
        $t = $line.Trim()
        if (-not $t -or $t.StartsWith("#")) { continue }
        $idx = $t.IndexOf("=")
        if ($idx -le 0) { continue }
        $k = $t.Substring(0, $idx).Trim()
        if ($k -eq $Key) {
            $v = $t.Substring($idx + 1).Trim()
            if (($v.StartsWith('"') -and $v.EndsWith('"')) -or ($v.StartsWith("'") -and $v.EndsWith("'"))) {
                if ($v.Length -ge 2) { $v = $v.Substring(1, $v.Length - 2) }
            }
            $result = $v
        }
    }
    return $result
}

function Set-CfgValue([string]$Key, [string]$Value) {
    New-Item -ItemType Directory -Force -Path $ConfigDir | Out-Null
    $lines = @()
    if (Test-Path $ConfigFile) {
        $lines = @(Get-Content -Path $ConfigFile -ErrorAction SilentlyContinue)
    }
    $out = New-Object System.Collections.Generic.List[string]
    $found = $false
    foreach ($line in $lines) {
        $t = if ($null -eq $line) { "" } else { $line.Trim() }
        $idx = $t.IndexOf("=")
        if ($idx -gt 0 -and -not $t.StartsWith("#") -and ($t.Substring(0, $idx).Trim() -eq $Key)) {
            if (-not $found) {
                $out.Add("$Key=$Value")
                $found = $true
            }
            continue
        }
        $out.Add($(if ($null -eq $line) { "" } else { $line }))
    }
    if (-not $found) { $out.Add("$Key=$Value") }
    $tmpCfg = "$ConfigFile.tmp.$([System.Guid]::NewGuid().ToString('N'))"
    [System.IO.File]::WriteAllLines($tmpCfg, $out, (New-Object System.Text.UTF8Encoding($false)))
    Move-Item -Force -Path $tmpCfg -Destination $ConfigFile
    $script:ConfigChanged = $true
}

function Remove-CfgValue([string]$Key) {
    if (-not (Test-Path $ConfigFile)) { return }
    $out = New-Object System.Collections.Generic.List[string]
    foreach ($line in (Get-Content -Path $ConfigFile -ErrorAction SilentlyContinue)) {
        $t = if ($null -eq $line) { "" } else { $line.Trim() }
        $idx = $t.IndexOf("=")
        if ($idx -gt 0 -and -not $t.StartsWith("#") -and ($t.Substring(0, $idx).Trim() -eq $Key)) {
            continue
        }
        $out.Add($(if ($null -eq $line) { "" } else { $line }))
    }
    $tmpCfg = "$ConfigFile.tmp.$([System.Guid]::NewGuid().ToString('N'))"
    [System.IO.File]::WriteAllLines($tmpCfg, $out, (New-Object System.Text.UTF8Encoding($false)))
    Move-Item -Force -Path $tmpCfg -Destination $ConfigFile
    $script:ConfigChanged = $true
}

function Clear-ModelKeys {
    foreach ($k in @(
        "YOHAKU_MODEL_PROTOCOL", "YOHAKU_MODEL_URL", "YOHAKU_MODEL_KEY", "YOHAKU_MODEL_NAME",
        "OPENAI_API_KEY", "OPENAI_BASE_URL", "OPENAI_MODEL",
        "ANTHROPIC_API_KEY", "ANTHROPIC_BASE_URL", "ANTHROPIC_MODEL",
        "GEMINI_API_KEY", "GOOGLE_API_KEY", "GEMINI_MODEL",
        "YOHAKU_REASONING_EFFORT"
    )) {
        Remove-CfgValue $k
    }
}

# --- Step 0: Binary detection, latest release download, and PATH ---

function Install-YohakuBinary {
    $destExe = Join-Path $InstallDir "yohaku.exe"
    $skipDl = $NoDownload.IsPresent

    if ($SelectedSections.Count -gt 0 -and -not $Force.IsPresent) {
        if (Test-Path $destExe) {
            $skipDl = $true
        } else {
            $cmd = Get-Command yohaku -ErrorAction SilentlyContinue
            if ($cmd) {
                $destExe = $cmd.Source
                $skipDl = $true
            }
        }
    }

    if ($skipDl) {
        if (-not (Test-Path $destExe)) {
            $cmd = Get-Command yohaku -ErrorAction SilentlyContinue
            if ($cmd) { $destExe = $cmd.Source }
            else { throw "-NoDownload set, but yohaku.exe was not found at $destExe or in PATH." }
        }
        Write-Host "Using installed Yohaku: $destExe"
    } else {
        $installedVer = ""
        if (Test-Path $destExe) {
            try {
                $vOut = (& $destExe --version 2>$null | Out-String).Trim()
                $parts = $vOut -split '\s+'
                if ($parts.Count -ge 2) { $installedVer = $parts[1] }
            } catch {}
        }

        $latestVer = ""
        if (-not $Force.IsPresent -and $installedVer) {
            try {
                $req = [System.Net.HttpWebRequest]::Create("https://github.com/$Repo/releases/latest")
                $req.Method = "HEAD"
                $req.AllowAutoRedirect = $true
                $req.Timeout = 8000
                $resp = $req.GetResponse()
                $finalUrl = $resp.ResponseUri.AbsoluteUri
                $resp.Close()
                if ($finalUrl -match '/tag/v?([^/]+)$') { $latestVer = $Matches[1] }
            } catch {}
        }

        if (-not $Force.IsPresent -and $installedVer -and $latestVer -and ($installedVer -eq $latestVer)) {
            Write-Host "Yohaku v$installedVer is already up to date ($destExe)"
        } else {
            $asset = "yohaku-windows-x86_64.zip"
            $url = "https://github.com/$Repo/releases/latest/download/$asset"
            $shaUrl = "$url.sha256"
            $tmp = Join-Path ([System.IO.Path]::GetTempPath()) ("yohaku-" + [System.Guid]::NewGuid().ToString("N"))
            New-Item -ItemType Directory -Force -Path $tmp | Out-Null
            try {
                $zipPath = Join-Path $tmp $asset
                Write-Host "Downloading $asset..."
                Invoke-WebRequest -Uri $url -OutFile $zipPath -UseBasicParsing

                try {
                    $expected = ((Invoke-WebRequest -Uri $shaUrl -UseBasicParsing).Content.Trim() -split '\s+')[0].ToLower()
                    $actual = (Get-FileHash -Algorithm SHA256 -Path $zipPath).Hash.ToLower()
                    if ($expected -ne $actual) { throw "Checksum mismatch!" }
                } catch {
                    if ($_.Exception.Message -eq "Checksum mismatch!") { throw }
                }

                New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
                Expand-Archive -Path $zipPath -DestinationPath $tmp -Force
                Copy-Item -Force (Join-Path $tmp "yohaku.exe") $destExe
                Write-Host "Installed Yohaku to $destExe"
            } finally {
                Remove-Item -Recurse -Force -ErrorAction SilentlyContinue $tmp
            }
        }
    }

    if ($env:YOHAKU_NO_MODIFY_PATH -ne "1") {
        $userPath = [Environment]::GetEnvironmentVariable("Path", "User")
        $entries = if ([string]::IsNullOrWhiteSpace($userPath)) { @() } else { $userPath -split ';' | Where-Object { -not [string]::IsNullOrWhiteSpace($_) } }
        if (-not ($entries | Where-Object { $_ -eq $InstallDir })) {
            $newUserPath = if ($entries.Count -eq 0) { $InstallDir } else { ($entries + $InstallDir) -join ';' }
            [Environment]::SetEnvironmentVariable("Path", $newUserPath, "User")
        }
    }
    if (-not (($env:Path -split ';') | Where-Object { $_ -eq $InstallDir })) {
        $env:Path = "$InstallDir;$env:Path"
    }

    return $destExe
}

# --- Step 1: Model Provider ---

function Invoke-ModelSetup {
    Write-Host "`n[1/5] Model Provider"
    $curProto = Get-CfgValue "YOHAKU_MODEL_PROTOCOL"
    $curModel = Get-CfgValue "OPENAI_MODEL"
    if (-not $curModel) { $curModel = Get-CfgValue "ANTHROPIC_MODEL" }
    if (-not $curModel) { $curModel = Get-CfgValue "GEMINI_MODEL" }
    if (-not $curModel) { $curModel = Get-CfgValue "YOHAKU_MODEL_NAME" }
    $hasKey = (Get-CfgValue "OPENAI_API_KEY") + (Get-CfgValue "ANTHROPIC_API_KEY") + (Get-CfgValue "GEMINI_API_KEY") + (Get-CfgValue "GOOGLE_API_KEY") + (Get-CfgValue "OPENAI_BASE_URL")

    if ($curProto -or $hasKey) {
        $pLabel = if ($curProto) { $curProto } else { "auto" }
        $mLabel = if ($curModel) { $curModel } else { "unset" }
        Write-Host "  Current: $pLabel ($mLabel)"
        if (Read-YesDefault "  Keep existing model configuration? [Y/n]: ") { return }
    }

    Write-Host "  1) OpenAI (Responses API)"
    Write-Host "  2) Anthropic (Claude)"
    Write-Host "  3) Google Gemini"
    Write-Host "  4) OpenAI-compatible (vLLM, Ollama, OpenRouter, etc.)"
    Write-Host "  5) OpenAI Codex (uses ``codex login``)"
    $choice = Read-PromptLine "  Provider [1/2/3/4/5] (default 1): "

    Clear-ModelKeys
    switch ($choice) {
        "2" {
            Set-CfgValue "YOHAKU_MODEL_PROTOCOL" "anthropic_compat"
            $k = Read-PromptHidden "  Anthropic API key: "
            if ($k) { Set-CfgValue "ANTHROPIC_API_KEY" $k }
            Set-CfgValue "ANTHROPIC_MODEL" (Read-PromptRequired "  Model name: ")
        }
        "3" {
            Set-CfgValue "YOHAKU_MODEL_PROTOCOL" "gemini"
            $k = Read-PromptHidden "  Gemini API key: "
            if ($k) { Set-CfgValue "GEMINI_API_KEY" $k }
            Set-CfgValue "GEMINI_MODEL" (Read-PromptRequired "  Model name: ")
        }
        "4" {
            Set-CfgValue "YOHAKU_MODEL_PROTOCOL" "openai_compat"
            Set-CfgValue "OPENAI_BASE_URL" (Read-PromptRequired "  Base URL: ")
            Set-CfgValue "OPENAI_MODEL" (Read-PromptRequired "  Model name: ")
            $k = Read-PromptHidden "  API key (Enter to skip): "
            if ($k) { Set-CfgValue "OPENAI_API_KEY" $k }
        }
        "5" {
            Set-CfgValue "YOHAKU_MODEL_PROTOCOL" "codex"
            Set-CfgValue "OPENAI_MODEL" (Read-PromptRequired "  Model name: ")
            $codexHome = if ($env:CODEX_HOME) { $env:CODEX_HOME } else { Join-Path $env:USERPROFILE ".codex" }
            $codexAuth = Join-Path $codexHome "auth.json"
            if (-not (Test-Path $codexAuth)) {
                Write-Host "  Note: $codexAuth not found - run 'codex login' before chatting."
            }
        }
        default {
            Set-CfgValue "YOHAKU_MODEL_PROTOCOL" "openai_responses"
            $k = Read-PromptHidden "  OpenAI API key: "
            if ($k) { Set-CfgValue "OPENAI_API_KEY" $k }
            Set-CfgValue "OPENAI_MODEL" (Read-PromptRequired "  Model name: ")
        }
    }

    $eff = Read-PromptLine "  Reasoning effort [low/medium/high/max] (Enter for default): "
    if ($eff -and ($eff.ToLower() -ne "default")) {
        Set-CfgValue "YOHAKU_REASONING_EFFORT" $eff
    }
    Write-Host "  Saved model config to $ConfigFile"
}

# --- Step 2: Telegram Bot + Live Owner Pairing ---

function Test-TelegramToken([string]$Token) {
    try {
        $resp = Invoke-RestMethod -Uri "$TgApiBase/bot$Token/getMe" -TimeoutSec 8 -ErrorAction Stop
        if ($resp -and $resp.ok -eq $true -and $resp.result -and $resp.result.username) {
            return @{ Status = "ok"; Username = [string]$resp.result.username }
        }
        return @{ Status = "rejected"; Username = "" }
    } catch {
        $statusCode = 0
        try { $statusCode = [int]$_.Exception.Response.StatusCode } catch {}
        if ($statusCode -in @(400, 401, 403, 404)) {
            return @{ Status = "rejected"; Username = "" }
        }
        return @{ Status = "offline"; Username = "" }
    }
}

function Invoke-TelegramLivePair([string]$Token, [string]$BotUser) {
    Write-Host "  Open @$BotUser in Telegram and send `"Hi`" (waiting up to 60s; Ctrl-C to pair later)..."
    $offset = 0
    $offsetPath = Join-Path $StateDir "telegram-offset.txt"
    if (Test-Path $offsetPath) {
        $raw = Get-Content -Path $offsetPath -Raw -ErrorAction SilentlyContinue
        if ($raw -and ($raw.Trim() -match '^\d+$')) { $offset = [int64]$raw.Trim() }
    }

    for ($i = 0; $i -lt 12; $i++) {
        try {
            $resp = Invoke-RestMethod -Uri "$TgApiBase/bot$Token/getUpdates?offset=$offset&timeout=5&allowed_updates=%5B%22message%22%5D" -TimeoutSec 10 -ErrorAction Stop
            if ($resp -and $resp.ok -eq $true -and $resp.result) {
                foreach ($u in $resp.result) {
                    $m = $u.message
                    if ($m -and $m.chat -and $m.from -and $m.chat.type -eq "private" -and -not $m.from.is_bot -and $m.from.id -and $m.chat.id) {
                        $ownerId = [string]$m.from.id
                        $chatId = [string]$m.chat.id
                        $nextOffset = ([int64]$u.update_id) + 1
                        Set-CfgValue "TELEGRAM_OWNER_ID" $ownerId
                        New-Item -ItemType Directory -Force -Path $StateDir | Out-Null
                        Set-Content -Path (Join-Path $StateDir "telegram-chat.txt") -Value $chatId
                        Set-Content -Path $offsetPath -Value $nextOffset
                        try {
                            $body = @{ chat_id = [int64]$chatId; text = "Paired with Yohaku! You are locked in as the sole owner." } | ConvertTo-Json -Compress
                            Invoke-RestMethod -Uri "$TgApiBase/bot$Token/sendMessage" -Method Post -ContentType "application/json" -Body $body -TimeoutSec 8 | Out-Null
                        } catch {}
                        Write-Host "  Paired with Telegram owner ID $ownerId (confirmation sent)."
                        return
                    }
                }
            }
        } catch {
            Start-Sleep -Seconds 2
        }
    }
    Write-Host "  Timed out waiting for message - send `"Hi`" to @$BotUser anytime after setup to pair."
}

function Invoke-TelegramSetup {
    Write-Host "`n[2/5] Telegram Bot (optional)"
    $curTok = Get-CfgValue "TELEGRAM_BOT_TOKEN"
    $needToken = $true
    $botUser = ""
    $verified = $false

    if ($curTok) {
        $check = Test-TelegramToken $curTok
        if ($check.Status -eq "ok") {
            $botUser = $check.Username
            $verified = $true
            Write-Host "  Current bot: @$botUser"
        } else {
            Write-Host "  Current bot token: saved (offline or unverified)"
        }
        if (Read-YesDefault "  Keep existing Telegram bot? [Y/n]: ") { $needToken = $false }
    }

    if ($needToken) {
        Write-Host "  To create a private bot: open @BotFather in Telegram -> send /newbot -> paste token below."
        while ($true) {
            $cand = Read-PromptHidden "  Telegram BotFather token (Enter to skip): "
            if (-not $cand) {
                Write-Host "  Skipped Telegram (add it anytime with: .\install.ps1 -Only telegram)"
                return
            }
            $check = Test-TelegramToken $cand
            if ($check.Status -eq "ok") {
                if ($curTok -and ($curTok -ne $cand)) {
                    Remove-CfgValue "TELEGRAM_OWNER_ID"
                    Remove-Item -Force -ErrorAction SilentlyContinue (Join-Path $StateDir "telegram-offset.txt")
                }
                Set-CfgValue "TELEGRAM_BOT_TOKEN" $cand
                $curTok = $cand
                $botUser = $check.Username
                $verified = $true
                Write-Host "  Verified Telegram bot: @$botUser"
                break
            } elseif ($check.Status -eq "rejected") {
                Write-Host "  Token was rejected by Telegram. Please check and try again (or press Enter to skip)."
            } else {
                if (Read-NoDefault "  Could not reach Telegram API (offline). Save token anyway? [y/N]: ") {
                    if ($curTok -and ($curTok -ne $cand)) {
                        Remove-CfgValue "TELEGRAM_OWNER_ID"
                        Remove-Item -Force -ErrorAction SilentlyContinue (Join-Path $StateDir "telegram-offset.txt")
                    }
                    Set-CfgValue "TELEGRAM_BOT_TOKEN" $cand
                    $curTok = $cand
                    Write-Host "  Saved Telegram token (offline)."
                    break
                }
            }
        }
    }

    $curOwner = Get-CfgValue "TELEGRAM_OWNER_ID"
    if ($curOwner) {
        Write-Host "  Telegram owner already paired (ID: $curOwner)."
    } elseif ($verified -and $curTok -and $botUser) {
        if (Read-YesDefault "  Pair your Telegram account now? [Y/n]: ") {
            Invoke-TelegramLivePair $curTok $botUser
        } else {
            Write-Host "  Tip: open @$botUser in Telegram and send `"Hi`" after setup to pair."
        }
    }
}

# --- Step 3: Signed-In Browser (Chrome / Edge / Brave CDP) ---

function Find-BrowserBinary {
    $explicit = Get-CfgValue "YOHAKU_CHROME_BIN"
    if (-not $explicit) { $explicit = $env:YOHAKU_CHROME_BIN }
    if ($explicit -and (Test-Path $explicit)) { return $explicit }

    $candidates = @(
        "C:\Program Files\Google\Chrome\Application\chrome.exe",
        "C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
        "C:\Program Files\Microsoft\Edge\Application\msedge.exe",
        "C:\Program Files\BraveSoftware\Brave-Browser\Application\brave.exe"
    )
    if ($env:LOCALAPPDATA) {
        $candidates += (Join-Path $env:LOCALAPPDATA "Google\Chrome\Application\chrome.exe")
        $candidates += (Join-Path $env:LOCALAPPDATA "BraveSoftware\Brave-Browser\Application\brave.exe")
        $pwRoot = Join-Path $env:LOCALAPPDATA "ms-playwright"
        if (Test-Path $pwRoot) {
            Get-ChildItem -Path $pwRoot -Filter "chrome.exe" -Recurse -ErrorAction SilentlyContinue | Select-Object -First 1 | ForEach-Object {
                $candidates += $_.FullName
            }
        }
    }
    foreach ($p in $candidates) {
        if ($p -and (Test-Path $p)) { return $p }
    }
    return ""
}

function Test-DefaultBrowserPath([string]$Path) {
    $defaults = @(
        "C:\Program Files\Google\Chrome\Application\chrome.exe",
        "C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
        "C:\Program Files\Microsoft\Edge\Application\msedge.exe",
        "C:\Program Files\BraveSoftware\Brave-Browser\Application\brave.exe"
    )
    if ($env:LOCALAPPDATA) {
        $defaults += (Join-Path $env:LOCALAPPDATA "Google\Chrome\Application\chrome.exe")
        $defaults += (Join-Path $env:LOCALAPPDATA "BraveSoftware\Brave-Browser\Application\brave.exe")
    }
    return ($defaults -contains $Path)
}

function Invoke-BrowserSetup([string]$YohakuBin) {
    Write-Host "`n[3/5] Signed-In Browser (Chrome CDP)"
    $chrome = Find-BrowserBinary
    if (-not $chrome) {
        $winget = Get-Command winget -ErrorAction SilentlyContinue
        if ($winget -and (Read-YesDefault "  Chrome/Edge not found. Install Google Chrome via winget? [Y/n]: ")) {
            try { & winget install -e --id Google.Chrome --accept-source-agreements --accept-package-agreements } catch {}
            $chrome = Find-BrowserBinary
        }
    }
    if (-not $chrome) {
        $custom = Read-PromptLine "  Custom Chrome/Edge binary path (Enter to skip): "
        if ($custom -and (Test-Path $custom)) {
            Set-CfgValue "YOHAKU_CHROME_BIN" $custom
            $chrome = $custom
        }
    }
    if (-not $chrome) {
        Write-Host "  Skipped browser setup (install Chrome later, then run: yohaku browser)"
        return
    }

    Write-Host "  Found browser: $chrome"
    if (-not (Test-DefaultBrowserPath $chrome)) {
        Set-CfgValue "YOHAKU_CHROME_BIN" $chrome
    }
    $cdpOut = try { (& $YohakuBin cdp 2>$null | Out-String) } catch { "" }
    if ($cdpOut -match 'ws:') {
        Write-Host "  Chrome CDP is already active."
        return
    }
    if (Read-YesDefault "  Launch Yohaku's persistent Chrome browser now? [Y/n]: ") {
        $prevChrome = $env:YOHAKU_CHROME_BIN
        $env:YOHAKU_CHROME_BIN = $chrome
        try { & $YohakuBin browser } catch { Write-Warning "Browser launch failed; retry later with 'yohaku browser'." }
        finally { $env:YOHAKU_CHROME_BIN = $prevChrome }
    }
}

# --- Step 4: Remote Handoff (cloudflared / tailscale) ---

function Invoke-HandoffSetup {
    Write-Host "`n[4/5] Remote Handoff (1-time mobile links)"
    $hasTs = [bool](Get-Command tailscale -ErrorAction SilentlyContinue)
    $cfLocal = Join-Path $InstallDir "cloudflared.exe"
    $hasCf = [bool](Get-Command cloudflared -ErrorAction SilentlyContinue) -or (Test-Path $cfLocal)

    if ($hasTs -and $hasCf) { Write-Host "  Remote handoff ready (tailscale + cloudflared)."; return }
    if ($hasTs) { Write-Host "  Remote handoff ready (tailscale)."; return }
    if ($hasCf) { Write-Host "  Remote handoff ready (cloudflared)."; return }

    Write-Host "  Neither tailscale nor cloudflared found (needed for 1-time mobile /handoff links)."
    if (-not (Read-YesDefault "  Install cloudflared into $InstallDir? [Y/n]: ")) {
        Write-Host "  Skipped remote handoff (links will be localhost-only until cloudflared/tailscale is installed)."
        return
    }

    New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
    $cfUrl = "https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-windows-amd64.exe"
    Write-Host "  Downloading cloudflared-windows-amd64.exe..."
    try {
        Invoke-WebRequest -Uri $cfUrl -OutFile $cfLocal -UseBasicParsing
        Write-Host "  Installed cloudflared to $cfLocal"
    } catch {
        Write-Warning "Failed to download cloudflared (you can install it manually later)."
    }
}

# --- Step 5: Background Service ---

function Test-DaemonRunning([string]$YohakuBin) {
    $out = try { (& $YohakuBin doctor 2>$null | Out-String) } catch { "" }
    return ($out -match 'Background daemon\s+running')
}

function Invoke-ServiceSetup([string]$YohakuBin) {
    Write-Host "`n[5/5] Background Service"
    $wasRunning = Test-DaemonRunning $YohakuBin
    if ($wasRunning) {
        if ($script:ConfigChanged) {
            if (-not (Read-YesDefault "  Restart background service to apply updated config? [Y/n]: ")) { return }
        } else {
            if (-not (Read-NoDefault "  Background service is already running. Restart? [y/N]: ")) { return }
        }
    } else {
        if (-not (Read-YesDefault "  Install & start background service? [Y/n]: ")) { return }
    }

    try { & $YohakuBin service install } catch { Write-Warning "Service install failed: $_" }
}

# --- Main ---

$YohakuBin = Install-YohakuBinary

if ($NoSetup.IsPresent -or $env:YOHAKU_NO_SETUP -eq "1") {
    return
}

if (-not [Environment]::UserInteractive -or [Console]::IsInputRedirected) {
    Write-Host "Non-interactive shell detected. Run 'yohaku setup' or re-run install.ps1 interactively."
    return
}

$env:YOHAKU_CONFIG_DIR = $ConfigDir
$env:YOHAKU_STATE_DIR = $StateDir
New-Item -ItemType Directory -Force -Path $ConfigDir | Out-Null
New-Item -ItemType Directory -Force -Path $StateDir | Out-Null

Write-Host "`n=== Yohaku Setup ==="
if (Test-WantSection "model")    { Invoke-ModelSetup }
if (Test-WantSection "telegram") { Invoke-TelegramSetup }
if (Test-WantSection "browser")  { Invoke-BrowserSetup $YohakuBin }
if (Test-WantSection "handoff")  { Invoke-HandoffSetup }
if (Test-WantSection "service") {
    Invoke-ServiceSetup $YohakuBin
} elseif ($script:ConfigChanged -and (Test-DaemonRunning $YohakuBin)) {
    Invoke-ServiceSetup $YohakuBin
}

Write-Host "`n=== Verification ==="
try { & $YohakuBin doctor } catch {}
Write-Host "`nDone! Chat via Telegram or run 'yohaku' in your terminal."
