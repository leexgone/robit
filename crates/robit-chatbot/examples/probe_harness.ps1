# 关闭路径探针 harness：stdin 管道保持打开但永不写入（模拟真实终端/服务场景）。
# 判定：GRACEFUL_DONE 打印之后，进程能否在限定时间内真正退出。
param(
    [string]$Exe = "",
    [string]$ProbeArgs = ""
)

# 默认 exe 路径相对脚本位置推导（脚本在 crates/robit-chatbot/examples/ 下）。
if (-not $Exe) {
    $repoRoot = Resolve-Path (Join-Path $PSScriptRoot "..\..\..")
    $Exe = Join-Path $repoRoot "target\debug\examples\shutdown_probe.exe"
}
if (-not (Test-Path $Exe)) {
    throw "找不到探针 exe：$Exe`n先跑：cargo build -p robit-chatbot --example shutdown_probe"
}

$psi = New-Object System.Diagnostics.ProcessStartInfo
$psi.FileName = $Exe
$psi.Arguments = $ProbeArgs
$psi.UseShellExecute = $false
$psi.RedirectStandardInput = $true    # 父进程持有写端且从不写、从不关 → 子进程读永久阻塞
$psi.RedirectStandardOutput = $true
$psi.RedirectStandardError = $true
$psi.CreateNoWindow = $true

$p = [System.Diagnostics.Process]::Start($psi)
$sw = [System.Diagnostics.Stopwatch]::StartNew()

$ready = $p.StandardOutput.ReadLine()
$done  = $p.StandardOutput.ReadLine()
"stdout[1] = $ready"
"stdout[2] = $done   (耗时 $($sw.ElapsedMilliseconds)ms)"

# 关键判定：优雅收尾已完成，进程应当立刻退出。
$exited = $p.WaitForExit(4000)
if ($exited) {
    "RESULT = EXITED  (exit code $($p.ExitCode), 总耗时 $($sw.ElapsedMilliseconds)ms)"
} else {
    "RESULT = HUNG    (GRACEFUL_DONE 之后 4s 仍未退出 —— Runtime::drop 在等无法取消的阻塞读)"
    $p.Kill()
    $p.WaitForExit(2000) | Out-Null
}
