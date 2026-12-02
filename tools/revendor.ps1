<#
.SYNOPSIS
    Re-import the vendored weixin-agent protocol layer into robit-wechat from an
    upstream checkout, applying the recorded mechanical transformations
    (crate:: path rewrite + lib.rs -> mod.rs). See
    crates/robit-wechat/src/weixin_agent/VENDOR.md and
    docs/robit-rfc-weixin-agent-vendoring.md §9.

.NOTES
    After running, REVIEW the git diff: it must contain only changes explained
    by VENDOR.md's delta list (typing API + re-vendor of the new upstream rev).
    NOT part of the build; maintenance tool only.
#>
[CmdletBinding()]
param(
    # Local clone of https://github.com/SpenserCai/weixin-agent-sdk-rs
    [string]$Repo = 'E:\GitHub\weixin-agent-sdk-rs',
    # Upstream revision to import from (tag/commit/branch), e.g. 'main' or 'v0.3.0'
    [string]$UpstreamRef = 'main',
    # Optional git ref holding robit's delta commits on top of UpstreamRef
    # (e.g. the fork's typing branch). When set, its tree is imported instead.
    [string]$DeltaRef = ''
)
$ErrorActionPreference = 'Stop'

$importRef = if ($DeltaRef) { $DeltaRef } else { $UpstreamRef }
$wsRoot = (Get-Location).Path
if (-not (Test-Path (Join-Path $wsRoot 'Cargo.toml'))) {
    throw 'run from the robit workspace root'
}
$dst = Join-Path $wsRoot 'crates\robit-wechat\src\weixin_agent'
$lic = Join-Path $wsRoot 'crates\robit-wechat\vendor-licenses\weixin-agent-LICENSE'

# 1) materialize the upstream tree without touching the user's checkout state
$head = git -C $Repo rev-parse HEAD
$tree = git -C $Repo rev-parse "$importRef^{tree}"
Write-Host "importing $importRef (tree $tree) from $Repo"
git -C $Repo checkout --quiet $importRef 2>$null

try {
    # 2) wipe + copy src/** except lib.rs (kept mirrored to mod.rs below)
    if (Test-Path $dst) { Remove-Item $dst -Recurse -Force }
    New-Item -ItemType Directory -Force -Path $dst | Out-Null
    Copy-Item (Join-Path $Repo 'src\*') -Destination $dst -Recurse -Force -Exclude 'lib.rs'

    # 3) lib.rs -> mod.rs: fixed vendoring header + upstream module/re-export body
    $libLines = Get-Content (Join-Path $Repo 'src\lib.rs')
    $firstMod = ($libLines | Select-String -Pattern '^(pub )?mod ' | Select-Object -First 1).LineNumber
    if (-not $firstMod) { throw 'upstream lib.rs: no module declarations found' }
    $body = $libLines[($firstMod - 1)..($libLines.Count - 1)] -join "`n"
    $header = @'
//! Vendored copy of `weixin-agent` (MIT) — pure protocol SDK for the Weixin
//! iLink Bot API. Upstream: <https://github.com/SpenserCai/weixin-agent-sdk-rs>
//! See [`VENDOR.md`] for the baseline revision and the recorded delta list.
//!
//! Do NOT edit this tree beyond the recorded deltas; upstream improvements go
//! to upstream first, then sync via `tools/revendor.ps1`. Lints are relaxed:
//! the goal is fidelity to upstream, not style.
#![allow(dead_code, unused_imports)]
#![allow(clippy::all, clippy::pedantic, clippy::missing_errors_doc)]
'@
    Set-Content -Path (Join-Path $dst 'mod.rs') -Value "$header`n`n$body" -NoNewline -Encoding utf8NoBOM

    # 4) mechanical path rewrite (crate root -> vendored module root)
    $n = 0
    Get-ChildItem $dst -Recurse -Filter '*.rs' | ForEach-Object {
        $raw = Get-Content $_.FullName -Raw
        $new = $raw -replace '\bcrate::', 'crate::weixin_agent::'
        if ($new -ne $raw) {
            Set-Content -Path $_.FullName -Value $new -NoNewline -Encoding utf8NoBOM
            $n++
        }
    }
    Write-Host "rewrote crate:: paths in $n files"

    # 5) license copy
    Copy-Item (Join-Path $Repo 'LICENSE') $lic -Force
} finally {
    # restore the clone's original checkout state
    git -C $Repo checkout --quiet $head 2>$null
}

# 6) reminder: update VENDOR.md's baseline row + delta list if the rev changed
Write-Host @"
done. follow-up checklist:
  1. update VENDOR.md: baseline = $importRef ($(git -C $Repo rev-parse --short $importRef)), date
  2. git diff  — every hunk must be explained by VENDOR.md's delta list
  3. cargo test -p robit-wechat --lib
"@
