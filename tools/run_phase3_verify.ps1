# Phase 3 Batch B 实窗口正交验收包装脚本（75s 硬超时 + taskkill 强杀整棵进程树）
param(
    [switch]$SummaryOnly
)

$ErrorActionPreference = "Stop"
$godot = "U:\anti\yz\tools\godot\Godot_v4.3-stable_win64_console.exe"
$proj = "U:\anti\yz\projects\YamitsukiYandere_iOS\godot_app"
$script = "U:\anti\yz\projects\YamitsukiYandere_iOS\tools\verify_phase3_orthogonal.gd"
$logDir = "U:\anti\yz\scratchpad\261209"
$logFile = Join-Path $logDir "godot_phase3_verify.log"
$tmpOut = Join-Path $logDir "_phase3_stdout.tmp"
$tmpErr = Join-Path $logDir "_phase3_stderr.tmp"

New-Item -ItemType Directory -Force -Path $logDir | Out-Null
New-Item -ItemType Directory -Force -Path "U:\anti\yz\temp\verify_phase3" | Out-Null

function Invoke-GodotWithTimeout {
    param(
        [string]$ExePath,
        [string[]]$ArgList,
        [int]$TimeoutMs,
        [string]$OutPath,
        [string]$ErrPath
    )
    $quoted = ($ArgList | ForEach-Object {
        if ($_ -match '\s') { '"' + $_ + '"' } else { $_ }
    }) -join ' '
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $ExePath
    $psi.Arguments = $quoted
    $psi.UseShellExecute = $false
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.CreateNoWindow = $false
    $psi.StandardOutputEncoding = [System.Text.Encoding]::UTF8
    $psi.StandardErrorEncoding = [System.Text.Encoding]::UTF8

    $proc = New-Object System.Diagnostics.Process
    $proc.StartInfo = $psi
    if (-not $proc.Start()) {
        throw "无法启动进程: $ExePath $quoted"
    }
    $outTask = $proc.StandardOutput.ReadToEndAsync()
    $errTask = $proc.StandardError.ReadToEndAsync()

    if (-not $proc.WaitForExit($TimeoutMs)) {
        & taskkill /F /T /PID $proc.Id 2>$null | Out-Null
        return @{ TimedOut = $true; ExitCode = 124; StdOut = ""; StdErr = "" }
    }
    $proc.WaitForExit()
    $stdoutText = $outTask.GetAwaiter().GetResult()
    $stderrText = $errTask.GetAwaiter().GetResult()
    if ($OutPath) { Set-Content -Path $OutPath -Value $stdoutText -Encoding UTF8 }
    if ($ErrPath) { Set-Content -Path $ErrPath -Value $stderrText -Encoding UTF8 }
    return @{ TimedOut = $false; ExitCode = $proc.ExitCode; StdOut = $stdoutText; StdErr = $stderrText }
}

# 先快速刷新一次导入（确保新脚本/场景缓存完整）
$impRes = Invoke-GodotWithTimeout -ExePath $godot -ArgList @("--headless", "--path", $proj, "--import") -TimeoutMs 45000 -OutPath $tmpOut -ErrPath $tmpErr
if ($impRes.TimedOut) {
    Write-Output "IMPORT_TIMEOUT_124"
    exit 124
}

# 启动实窗口 GPU 渲染正交验收（75s 硬超时）
$verRes = Invoke-GodotWithTimeout -ExePath $godot -ArgList @("--path", $proj, "--resolution", "1280x720", "--script", $script) -TimeoutMs 75000 -OutPath $tmpOut -ErrPath $tmpErr
if ($verRes.TimedOut) {
    Write-Output "VERIFY_TIMEOUT_124"
    exit 124
}

$exitCode = $verRes.ExitCode
$outLines = @()
if (Test-Path $tmpOut) { $outLines = Get-Content $tmpOut -Encoding UTF8 }
$errLines = @()
if (Test-Path $tmpErr) { $errLines = Get-Content $tmpErr -Encoding UTF8 }

$combined = @("=== STDOUT ===") + $outLines + @("=== STDERR ===") + $errLines
Set-Content -Path $logFile -Value $combined -Encoding UTF8
Remove-Item -Force -ErrorAction SilentlyContinue $tmpOut, $tmpErr

$errorHits = @($combined | Where-Object { $_ -match "ERROR:|SCRIPT ERROR:|Leaked|\[FAIL\]" })
Write-Output "EXIT_CODE=$exitCode"
Write-Output "ERROR_COUNT=$($errorHits.Count)"
Write-Output "LOG_FILE=$logFile"

if ($SummaryOnly) {
    $outLines | Where-Object { $_ -match "\[PHASE3_VERIFY\]" } | ForEach-Object { Write-Output $_ }
    if ($errorHits.Count -gt 0) {
        Write-Output "--- ERRORS ---"
        $errorHits | ForEach-Object { Write-Output $_ }
    }
} else {
    $combined | ForEach-Object { Write-Output $_ }
}

if ($exitCode -ne 0) { exit $exitCode }
if ($errorHits.Count -gt 0) { exit 2 }
exit 0
