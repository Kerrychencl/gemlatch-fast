#requires -Version 5.1
[CmdletBinding()]
param(
    [int]$CdpPort = 9222,
    [string]$ProfileDir = (Join-Path $env:LOCALAPPDATA 'gemlatch-chrome-profile'),
    [string]$Url = 'https://gemini.google.com/app?hl=en',
    [string]$ChromePath = '',
    [string]$UiUrl = '',
    [switch]$OnlyIfRunning
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$cdpUrl = "http://127.0.0.1:$CdpPort/json/version"

function Open-CdpUiTab {
    param([int]$TargetPort, [string]$TargetUrl)
    if ([string]::IsNullOrWhiteSpace($TargetUrl)) { return $true }
    $normalized = $TargetUrl.TrimEnd('/')
    try {
        $tabs = Invoke-RestMethod -Uri "http://127.0.0.1:$TargetPort/json/list" -TimeoutSec 2 -Proxy $null
        $hit = @($tabs | Where-Object {
            $null -ne $_ -and
            $_.PSObject.Properties['type'] -and $_.type -eq 'page' -and
            $_.PSObject.Properties['url'] -and -not [string]::IsNullOrWhiteSpace([string]$_.url) -and
            ([string]$_.url).TrimEnd('/') -ieq $normalized
        })
        if ($hit.Count -gt 0) {
            Write-Host "Monitor UI tab is already open in CDP Chrome ($TargetUrl)." -ForegroundColor Green
            return $true
        }
    } catch { }
    $newEndpoint = "http://127.0.0.1:$TargetPort/json/new?$TargetUrl"
    try {
        Invoke-RestMethod -Method Put -Uri $newEndpoint -TimeoutSec 2 -Proxy $null | Out-Null
        Write-Host "Opened Monitor UI tab in CDP Chrome ($TargetUrl)." -ForegroundColor Green
        return $true
    } catch { }
    try {
        Invoke-RestMethod -Method Get -Uri $newEndpoint -TimeoutSec 2 -Proxy $null | Out-Null
        Write-Host "Opened Monitor UI tab in CDP Chrome ($TargetUrl)." -ForegroundColor Green
        return $true
    } catch {
        Write-Warning "Could not open Monitor UI tab in CDP Chrome; open $TargetUrl manually."
        return $false
    }
}

try {
    $existing = Invoke-RestMethod -Uri $cdpUrl -TimeoutSec 1 -Proxy $null
    if ($null -ne $existing) {
        Write-Host "CDP Chrome is already running on 127.0.0.1:$CdpPort." -ForegroundColor Green
        $ok = Open-CdpUiTab -TargetPort $CdpPort -TargetUrl $UiUrl
        if ($ok) { exit 0 } else { exit 1 }
    }
} catch { }

if ($OnlyIfRunning) {
    exit 2
}

$resolvedChrome = $null
$browserLabel = 'Chrome'
if (-not [string]::IsNullOrWhiteSpace($ChromePath)) {
    if (-not (Test-Path -LiteralPath $ChromePath -PathType Leaf)) {
        throw "Specified -ChromePath does not exist: $ChromePath"
    }
    $resolvedChrome = (Resolve-Path -LiteralPath $ChromePath -ErrorAction Stop).ProviderPath
    if ([System.IO.Path]::GetFileName($resolvedChrome) -ieq 'msedge.exe') {
        $browserLabel = 'Microsoft Edge'
    }
} else {
    $candidates = @(
        (Join-Path $env:ProgramFiles 'Google\Chrome\Application\chrome.exe'),
        (Join-Path ${env:ProgramFiles(x86)} 'Google\Chrome\Application\chrome.exe'),
        (Join-Path $env:LOCALAPPDATA 'Google\Chrome\Application\chrome.exe')
    ) | Where-Object { -not [string]::IsNullOrWhiteSpace($_) }
    foreach ($candidate in $candidates) {
        if (Test-Path -LiteralPath $candidate -PathType Leaf) {
            $resolvedChrome = $candidate
            break
        }
    }
}

if ([string]::IsNullOrWhiteSpace($resolvedChrome) -and [string]::IsNullOrWhiteSpace($ChromePath)) {
    $edgeCandidates = @(
        (Join-Path ${env:ProgramFiles(x86)} 'Microsoft\Edge\Application\msedge.exe'),
        (Join-Path $env:ProgramFiles 'Microsoft\Edge\Application\msedge.exe'),
        (Join-Path $env:LOCALAPPDATA 'Microsoft\Edge\Application\msedge.exe')
    ) | Where-Object { -not [string]::IsNullOrWhiteSpace($_) }
    foreach ($candidate in $edgeCandidates) {
        if (Test-Path -LiteralPath $candidate -PathType Leaf) {
            $resolvedChrome = $candidate
            $browserLabel = 'Microsoft Edge'
            Write-Host 'Google Chrome (chrome.exe) not found in standard paths; falling back to Microsoft Edge (msedge.exe).' -ForegroundColor Yellow
            if (-not $PSBoundParameters.ContainsKey('ProfileDir')) {
                $ProfileDir = Join-Path $env:LOCALAPPDATA 'gemlatch-edge-profile'
            }
            break
        }
    }
}

if ([string]::IsNullOrWhiteSpace($resolvedChrome)) {
    throw ("Neither chrome.exe nor msedge.exe was found in standard paths (ProgramFiles, ProgramFiles(x86), LOCALAPPDATA).`n" +
        'Pass -ChromePath "<full-path-to-chrome-or-msedge.exe>" and retry.')
}

if (-not (Test-Path -LiteralPath $ProfileDir -PathType Container)) {
    New-Item -ItemType Directory -Path $ProfileDir -Force | Out-Null
}

$chromeArgs = @(
    "--remote-debugging-port=$CdpPort",
    ('--user-data-dir="{0}"' -f $ProfileDir),
    '--disable-background-timer-throttling',
    '--disable-backgrounding-occluded-windows',
    '--disable-renderer-backgrounding'
)
if (-not [string]::IsNullOrWhiteSpace($UiUrl)) {
    $chromeArgs += ('"{0}"' -f $UiUrl)
}
$chromeArgs += ('"{0}"' -f $Url)

Write-Host "Starting $browserLabel with CDP on 127.0.0.1:$CdpPort..." -ForegroundColor Cyan
Start-Process -FilePath $resolvedChrome -ArgumentList $chromeArgs | Out-Null

$timer = [Diagnostics.Stopwatch]::StartNew()
$ready = $false
while ($timer.Elapsed.TotalSeconds -lt 8) {
    try {
        $version = Invoke-RestMethod -Uri $cdpUrl -TimeoutSec 1 -Proxy $null
        if ($null -ne $version) {
            $ready = $true
            break
        }
    } catch { }
    Start-Sleep -Milliseconds 200
}

if (-not $ready) {
    throw "$browserLabel CDP did not become ready on 127.0.0.1:$CdpPort within 8 seconds."
}

Write-Host "CDP $browserLabel ready on 127.0.0.1:$CdpPort (profile: $ProfileDir)." -ForegroundColor Green
Write-Host 'Next steps:' -ForegroundColor Cyan
Write-Host "  1. Sign in to your personal Google account in that $browserLabel window and set UI language to English (US)."
Write-Host "  2. Run: .\gemlatch.exe doctor --cdp-port $CdpPort"
