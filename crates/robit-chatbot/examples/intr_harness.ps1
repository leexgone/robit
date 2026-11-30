# 字节通道端到端验证：往子进程 stdin 写 0x03（伪终端里 Ctrl+C 的真实形态）。
#
#   pwsh -NoProfile -File crates/robit-chatbot/examples/intr_harness.ps1            # 按一次
#   pwsh -NoProfile -File crates/robit-chatbot/examples/intr_harness.ps1 -Presses 2 # 按两次
#
# 预期：
#   1 次 → SOURCE=stdin_byte / GRACEFUL_DONE / EXITED code 0
#   2 次 → 第一次优雅，收尾停留期间第二次 → EXITED code 1（强退）
#
# 这条脚本抓过一个真 bug：曾用 CancellationToken 传字节信号，而它电平触发且
# 永不复位，一个 0x03 会被计成两次请求 → 直接强退、优雅收尾走不到。
param([int]$Presses = 1)

$repoRoot = Resolve-Path (Join-Path $PSScriptRoot "..\..\..")
$exe = Join-Path $repoRoot "target\debug\examples\intr_probe.exe"
if (-not (Test-Path $exe)) {
    throw "找不到探针：$exe`n先跑：cargo build -p robit-chatbot --example intr_probe"
}

$psi = New-Object System.Diagnostics.ProcessStartInfo
$psi.FileName = $exe
if ($Presses -ge 2) { $psi.Arguments = "--linger 3000" }   # 模拟优雅收尾进行中
$psi.UseShellExecute = $false
$psi.RedirectStandardInput = $true
$psi.RedirectStandardOutput = $true
$psi.RedirectStandardError = $true
$psi.CreateNoWindow = $true

$p = [System.Diagnostics.Process]::Start($psi)
$null = $p.StandardOutput.ReadLine()                       # READY
Start-Sleep -Milliseconds 150

$p.StandardInput.BaseStream.WriteByte(0x03)
$p.StandardInput.BaseStream.Flush()
"第一次: " + $p.StandardOutput.ReadLine()                   # SOURCE=
"        " + $p.StandardOutput.ReadLine()                   # GRACEFUL_DONE

if ($Presses -ge 2) {
    "        " + $p.StandardOutput.ReadLine()               # LINGERING
    Start-Sleep -Milliseconds 200
    $p.StandardInput.BaseStream.WriteByte(0x03)
    $p.StandardInput.BaseStream.Flush()
}

$exited = $p.WaitForExit(4000)
if ($exited) {
    $expect = if ($Presses -ge 2) { 1 } else { 0 }
    $verdict = if ($p.ExitCode -eq $expect) { "OK" } else { "UNEXPECTED" }
    "RESULT = EXITED code $($p.ExitCode) (期望 $expect) → $verdict"
    $err = $p.StandardError.ReadToEnd().Trim()
    if ($err) { "stderr: $err" }
} else {
    "RESULT = HUNG"
    $p.Kill()
}
