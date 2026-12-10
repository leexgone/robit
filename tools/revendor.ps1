<#
.SYNOPSIS
    Re-import a vendored upstream protocol SDK into its robit crate, applying the
    recorded mechanical transformations: crate path rewrite, lib.rs -> mod.rs, and
    the ```no_run -> ```ignore doc-example swap.

.DESCRIPTION
    One script, one row per vendored package in $PACKAGES; each row carries that
    package's target directory, license copies, mod.rs header and rewrite rules.
    Per-package baselines and delta lists: the VENDOR.md inside each target dir.
    Runbooks: docs/robit-rfc-weixin-agent-vendoring.md §9 (wechat-agent),
    docs/robit-rfc-feishu-bot-design.md §6.10 (feishu-ws).

    -Repo accepts a git clone (the import ref is checked out, then restored) or an
    unpacked directory such as a crates.io .crate. Directory import is the normal
    path for feishu-ws: that release has one commit, no tags, and our baseline is
    the published package — not a ref.

    This script NEVER writes a crate's src/lib.rs. The `#[rustfmt::skip]` above the
    vendored `mod` declaration in lib.rs is robit-owned code and the only fmt guard
    that holds on stable rustfmt (`exclude` in .rustfmt.toml is nightly-only and
    here just warns); regenerating lib.rs would drop the guard and let `cargo fmt`
    reformat the vendored tree away from byte-faithfulness to upstream.

.NOTES
    After running, REVIEW the git diff: it must contain only changes explained by
    that package's VENDOR.md delta list. Deltas recorded as manual steps (feishu-ws
    delta 2 let-chain, delta 3 TLS provider gating) are NOT applied here — this
    script provides the mechanism (-DeltaRef for a fork carrying them) and the
    mechanical rules; the rest is re-applied by hand and re-read against VENDOR.md.
    NOT part of the build; maintenance tool only. Assertions: tools/tests/.
#>
[CmdletBinding()]
param(
    # Which vendored package to re-import; see $PACKAGES below.
    [string]$Package = 'wechat-agent',
    # Upstream source: git clone or unpacked directory. Defaults to the package row.
    [string]$Repo = '',
    # Upstream revision to import from (tag/commit/branch), e.g. 'main' or 'v0.3.0'.
    # Git sources only; ignored for a directory import.
    [string]$UpstreamRef = '',
    # Optional git ref holding robit's delta commits on top of UpstreamRef
    # (e.g. the fork's typing branch). When set, its tree is imported instead.
    [string]$DeltaRef = '',
    # Print the plan and write nothing: no workspace files, no target directory,
    # and no checkout of the upstream clone (blobs are read from the object store).
    [switch]$DryRun
)
$ErrorActionPreference = 'Stop'

$HEADER_WECHAT = @'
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

# __VERSION__ is replaced with the row's `version` at generation time, so a
# re-vendor of a newer release cannot silently write a stale version into mod.rs.
$HEADER_FEISHU = @'
//! Vendored copy of `feishu-ws` __VERSION__ (MIT OR Apache-2.0) — pure protocol SDK for
//! the Feishu / Lark long connection, plus the deltas recorded in [`VENDOR.md`].
//! Upstream: <https://github.com/sycamore792/feishu-ws>
//!
//! Do NOT edit this tree beyond the recorded deltas, and NEVER run `cargo fmt` on
//! it: the `#[rustfmt::skip]` on the `mod feishu_ws;` declaration in `../lib.rs`
//! is the only guard that holds on stable rustfmt (the `exclude` key in
//! `.rustfmt.toml` is nightly-only). Upstream improvements go to upstream first,
//! then re-import per the runbook in [`VENDOR.md`]. Lints are relaxed
//! module-wide: the goal here is fidelity to upstream, not style.
#![allow(dead_code, unused_imports)]
#![allow(clippy::all, clippy::pedantic, clippy::missing_errors_doc)]
'@

$PACKAGES = [ordered]@{
    'wechat-agent' = @{
        name     = 'weixin-agent'
        crate    = 'robit-wechat'
        repo     = 'E:\GitHub\weixin-agent-sdk-rs'
        ref      = 'main'
        dst      = 'crates\robit-wechat\src\weixin_agent'
        lic      = @(@{ up = 'LICENSE'; to = 'crates\robit-wechat\vendor-licenses\weixin-agent-LICENSE' })
        extra    = @()
        header   = $HEADER_WECHAT
        # This package's mod.rs carries a rewritten doc header instead of upstream's
        # module docs (VENDOR.md delta 2), and its body starts at the first `mod`
        # line — the rule the single-package version of this script used. Do not
        # "align" it with feishu-ws: the two trees record their doc blocks differently.
        keepDocs = $false
        rewrite  = @(
            @{ from = '\bcrate::'; to = 'crate::weixin_agent::' }
        )
        check    = @(
            'cargo test -p robit-wechat --lib'
        )
    }
    'feishu-ws' = @{
        name     = 'feishu-ws'
        crate    = 'robit-feishu'
        version  = '0.1.0'
        repo     = ''
        dst      = 'crates\robit-feishu\src\feishu_ws'
        lic      = @(
            @{ up = 'LICENSE-MIT'; to = 'crates\robit-feishu\vendor-licenses\feishu-ws-LICENSE-MIT' },
            @{ up = 'LICENSE-APACHE'; to = 'crates\robit-feishu\vendor-licenses\feishu-ws-LICENSE-APACHE' }
        )
        # Upstream's e2e tests reach into the private vendored layer, so they land
        # as a #[cfg(test)] module of robit-feishu instead of tests/ (declared in
        # src/lib.rs, which this script does not touch).
        extra    = @(@{ up = 'tests/fake_feishu.rs'; to = 'crates\robit-feishu\src\fake_feishu.rs' })
        header   = $HEADER_FEISHU
        # VENDOR.md delta 1 lives inside upstream's `//!` module doc block, so the
        # block has to survive the lib.rs -> mod.rs step (Task 2 finding).
        keepDocs = $true
        rewrite  = @(
            @{ from = '\bcrate::'; to = 'crate::feishu_ws::'; skipDocs = $true },
            # covers `use feishu_ws::` too. The lookbehind keeps the first rule's
            # output (`crate::feishu_ws::`) from being prefixed a second time.
            @{ from = '(?<!crate::)\bfeishu_ws::'; to = 'crate::feishu_ws::'; skipDocs = $true },
            @{ from = '```no_run'; to = '```ignore' }
        )
        check    = @(
            'cargo test -p robit-feishu --lib   # 8 passed; e2e flakes are upstream race, see VENDOR.md'
            'cargo clippy -p robit-feishu --all-targets'
            'cargo fmt -p robit-feishu -- --check   # exit 0 = the #[rustfmt::skip] guard still holds'
        )
    }
}

if (-not $PACKAGES.Contains($Package)) {
    Write-Error "-Package '$Package' is not vendored here. available: $(($PACKAGES.Keys | Sort-Object) -join ', ')" -ErrorAction Continue
    exit 2
}
$pkg = $PACKAGES[$Package]

$wsRoot = (Get-Location).Path
if (-not (Test-Path (Join-Path $wsRoot 'Cargo.toml'))) {
    throw 'run from the robit workspace root'
}
if (-not $Repo) { $Repo = $pkg.repo }
if (-not $Repo) { throw "no default upstream for '$Package': pass -Repo <git clone or unpacked crate dir>" }
if (-not (Test-Path -LiteralPath $Repo)) { throw "upstream source not found: $Repo" }
$Repo = (Resolve-Path -LiteralPath $Repo).Path
$isGit = Test-Path -LiteralPath (Join-Path $Repo '.git')
if (-not $isGit -and ($UpstreamRef -or $DeltaRef)) {
    Write-Warning "$Repo has no .git: -UpstreamRef/-DeltaRef are ignored, the directory tree is imported as-is"
}
$importRef = if ($DeltaRef) { $DeltaRef } elseif ($UpstreamRef) { $UpstreamRef } elseif ($isGit) { $pkg.ref } else { '' }
$dst = Join-Path $wsRoot $pkg.dst

function Convert-ToNative([string]$Rel) { $Rel -replace '/', [IO.Path]::DirectorySeparatorChar }

# Upstream file list under src/, except the crate root (mirrored to mod.rs in step 3).
function Get-UpstreamSrcFiles {
    if ($isGit -and $DryRun) {
        return @(git -C $Repo ls-tree -r --name-only $importRef -- src | Where-Object { $_ -notmatch '(^|/)lib\.rs$' })
    }
    $srcRoot = Join-Path $Repo 'src'
    if (-not (Test-Path -LiteralPath $srcRoot)) { throw "no src/ directory in $Repo" }
    @(Get-ChildItem -LiteralPath $srcRoot -Recurse -File |
        ForEach-Object { ('src/' + $_.FullName.Substring($srcRoot.Length + 1)) -replace '\\', '/' } |
        Where-Object { $_ -notmatch '(^|/)lib\.rs$' })
}

# Upstream text as a line array. git + -DryRun reads the blob straight from the
# object store (so a dry run cannot check the user's clone out); otherwise the
# tree is already materialized on disk — directory import, or step 1's checkout.
function Get-UpstreamLines([string]$Rel) {
    if ($isGit -and $DryRun) { return @(git -C $Repo show "${importRef}:$Rel") }
    @(Get-Content -LiteralPath (Join-Path $Repo (Convert-ToNative $Rel)))
}

# Mechanical rewrite rules of the selected package. -Docs skips the rules marked
# skipDocs: doc examples keep upstream's own crate name on purpose (delta 1 makes
# them ```ignore, so they are never compiled).
function Convert-VendoredText([string]$Text, [switch]$Docs) {
    foreach ($rule in $pkg.rewrite) {
        if ($Docs -and $rule.skipDocs) { continue }
        $Text = $Text -replace $rule.from, $rule.to
    }
    return $Text
}

# 1) materialize the upstream tree without losing the user's checkout state
if ($isGit) {
    $head = git -C $Repo rev-parse HEAD
    $tree = git -C $Repo rev-parse "$importRef^{tree}"
    Write-Host "[1] importing $importRef (tree $tree) from git clone $Repo"
    if ($DryRun) {
        Write-Host '    -DryRun: reading blobs from the object store, no checkout'
    } else {
        git -C $Repo checkout --quiet $importRef 2>$null
    }
    $baseline = "$($pkg.name) $importRef ($(git -C $Repo rev-parse --short $importRef))"
} else {
    Write-Host "[1] importing unpacked directory $Repo ($($pkg.name): no git metadata, crates.io package baseline)"
    $baseline = $pkg.name
    $vcs = Join-Path $Repo '.cargo_vcs_info.json'
    if (Test-Path -LiteralPath $vcs) {
        $sha = (Get-Content -LiteralPath $vcs -Raw | ConvertFrom-Json).git.sha1
        if ($sha) { $baseline = "$($pkg.name) $sha" }
    }
}

try {
    # 2) wipe + copy src/** except lib.rs, plus the package's extra files
    $srcRels = @(Get-UpstreamSrcFiles)
    $extraNote = ($pkg.extra | ForEach-Object { " + $($_.up) -> $($_.to)" }) -join ''
    Write-Host "[2] replacing $dst with $($srcRels.Count) files from src/$extraNote"
    if (-not $DryRun) {
        if (Test-Path -LiteralPath $dst) { Remove-Item -LiteralPath $dst -Recurse -Force }
        $copies = @($srcRels | ForEach-Object { @{ up = $_; to = (Join-Path $dst (Convert-ToNative ($_ -replace '^src/', ''))) } }) +
            @($pkg.extra | ForEach-Object { @{ up = $_.up; to = Join-Path $wsRoot $_.to } })
        foreach ($c in $copies) {
            New-Item -ItemType Directory -Force -Path (Split-Path $c.to) | Out-Null
            Copy-Item -LiteralPath (Join-Path $Repo (Convert-ToNative $c.up)) -Destination $c.to -Force
        }
    }

    # 3) lib.rs -> mod.rs: fixed vendoring header + upstream body
    $libLines = Get-UpstreamLines 'src/lib.rs'
    $firstMod = ($libLines | Select-String -Pattern '^(pub )?mod ' | Select-Object -First 1).LineNumber
    if (-not $firstMod) { throw 'upstream lib.rs: no module declarations found' }
    $body = Convert-VendoredText ($libLines[($firstMod - 1)..($libLines.Count - 1)] -join "`n")
    $header = $pkg.header
    if ($header -match '__VERSION__') { $header = $header -replace '__VERSION__', $pkg.version }
    if ($pkg.keepDocs) {
        $docEnd = 0
        while ($docEnd -lt $libLines.Count -and $libLines[$docEnd] -match '^//!') { $docEnd++ }
        if (-not $docEnd) { throw "upstream lib.rs: no leading //! module doc block, but $($pkg.name) is marked keepDocs" }
        $docs = Convert-VendoredText (($libLines[0..($docEnd - 1)] -join "`n")) -Docs
        # trailing newline kept: upstream lib.rs ends with one, like every copied file
        $modRs = "$header`n`n$docs`n`n$body`n"
        Write-Host "[3] mod.rs = vendoring header + upstream module doc block kept (lines 1-$docEnd) + body from line $firstMod"
    } else {
        $modRs = "$header`n`n$body"
        Write-Host "[3] mod.rs = vendoring header + body from line $firstMod"
    }
    if ($DryRun) {
        Write-Host '    (not written)'
    } else {
        Set-Content -LiteralPath (Join-Path $dst 'mod.rs') -Value $modRs -NoNewline -Encoding utf8NoBOM
    }

    # 4) mechanical path rewrite; mod.rs is already final from step 3
    $rules = ($pkg.rewrite | ForEach-Object { "'$($_.from)' -> '$($_.to)'" }) -join ', '
    if ($DryRun) {
        Write-Host "[4] rewrite $($srcRels.Count + $pkg.extra.Count) files (mod.rs excluded): $rules"
    } else {
        $files = @(Get-ChildItem $dst -Recurse -Filter '*.rs' | Where-Object { $_.Name -ne 'mod.rs' }) +
            @($pkg.extra | ForEach-Object { Get-Item -LiteralPath (Join-Path $wsRoot $_.to) })
        $n = 0
        foreach ($f in $files) {
            $raw = Get-Content -LiteralPath $f.FullName -Raw
            $new = Convert-VendoredText $raw
            if ($new -ne $raw) {
                Set-Content -LiteralPath $f.FullName -Value $new -NoNewline -Encoding utf8NoBOM
                $n++
            }
        }
        Write-Host "[4] rewrote vendored paths in $n/$($files.Count) files: $rules"
    }

    # 5) license copies (feishu-ws is MIT OR Apache-2.0: both files, not one merged)
    foreach ($l in $pkg.lic) {
        $to = Join-Path $wsRoot $l.to
        Write-Host "[5] license: $($l.up) -> $to"
        if (-not $DryRun) {
            New-Item -ItemType Directory -Force -Path (Split-Path $to) | Out-Null
            Copy-Item -LiteralPath (Join-Path $Repo (Convert-ToNative $l.up)) -Destination $to -Force
        }
    }
} finally {
    # restore the clone's original checkout state
    if ($isGit -and -not $DryRun) { git -C $Repo checkout --quiet $head 2>$null }
}

# 6) reminder: update VENDOR.md's baseline row + delta list if the rev changed
if ($DryRun) {
    Write-Host 'dry run complete — nothing was written. planned follow-up:'
} else {
    Write-Host 'done. follow-up checklist:'
}
$verNote = if ($pkg.ContainsKey('version')) { ", and tools/revendor.ps1's version row (now $($pkg.version))" } else { '' }
Write-Host "  1. update $(Split-Path $dst -Leaf)\VENDOR.md: baseline = $baseline, date$verNote"
Write-Host @'
  2. git diff — the diff must contain ONLY the deltas listed in VENDOR.md; any
     unexplained hunk means upstream changed: re-read VENDOR.md. Deltas recorded
     there as manual steps (e.g. let-chain, TLS provider gating) are re-applied by hand.
'@
foreach ($c in $pkg.check) { Write-Host "  3. $c" }
