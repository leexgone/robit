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
    the published package — not a ref (the row's `ref` is empty on purpose, so a
    clone without -UpstreamRef fails with that advice instead of a git error).

    What this script writes is upstream output plus the generated mod.rs and the
    license copies. It never writes a crate's src/lib.rs — the `#[rustfmt::skip]`
    above the vendored `mod` declaration there is robit-owned code and the only fmt
    guard that holds on stable rustfmt (`exclude` in .rustfmt.toml is nightly-only
    and here just warns); losing it would let `cargo fmt` reformat the vendored tree
    away from byte-faithfulness to upstream. It also keeps the target directory's
    VENDOR.md across the rebuild: that file is robit's own record and may carry
    uncommitted edits when a re-vendor starts.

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

# shortcut: -DryRun previews upstream text read out of git's stdout, and a non-UTF8
# console codepage (typical on zh-CN Windows) mangles CJK doc lines in that preview.
# The real run reads files from disk with Get-Content and is unaffected.
if ($DryRun) { try { [Console]::OutputEncoding = [Text.Encoding]::UTF8 } catch { } }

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

# Every key below is required (validated further down): a row that silently falls
# back to a default would change what lands — a missing `keepDocs` in particular
# means "drop the upstream module doc block", which is the bug Step 6.5 exists to
# prevent, and a missing `lic` means the license copy quietly never happens.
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
        # "align" it with feishu-ws: the two trees record their doc blocks differently
        # (upstream weixin-agent DOES have a leading //! block; it is dropped on
        # purpose, together with its crate-level #![...] attributes).
        keepDocs = $false
        rewrite  = @(
            @{ from = '\bcrate::'; to = 'crate::weixin_agent::' }
        )
        check    = @(
            'cargo test -p {crate} --lib'
        )
    }
    'feishu-ws' = @{
        name     = 'feishu-ws'
        crate    = 'robit-feishu'
        version  = '0.1.0'
        repo     = ''
        # No default ref: upstream has no tags and our baseline is the published
        # package. Pass -UpstreamRef <sha> explicitly if you clone it instead.
        ref      = ''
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
            'cargo test -p {crate} --lib   # all green (the 8 vendored tests are in-tree; e2e determinism: VENDOR.md delta 5)'
            'cargo clippy -p {crate} --all-targets'
            'cargo fmt -p {crate} -- --check   # exit 0 = the #[rustfmt::skip] guard still holds'
        )
    }
}

if (-not $PACKAGES.Contains($Package)) {
    Write-Error "-Package '$Package' is not vendored here. available: $(($PACKAGES.Keys | Sort-Object) -join ', ')" -ErrorAction Continue
    exit 2
}
$pkg = $PACKAGES[$Package]
foreach ($key in 'name', 'crate', 'repo', 'ref', 'dst', 'lic', 'extra', 'header', 'keepDocs', 'rewrite', 'check') {
    if (-not $pkg.ContainsKey($key)) { throw "package row '$Package' is missing required key '$key'" }
}
if ($pkg.header -match '__VERSION__' -and -not $pkg.version) {
    throw "package row '$Package' has __VERSION__ in its header but no version key"
}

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
if ($isGit -and -not $importRef) {
    throw "'$Package' has no default ref (upstream publishes no tags; the crates.io package is the baseline). Import the unpacked crate directory, or pass -UpstreamRef <sha>."
}
$dst = Join-Path $wsRoot $pkg.dst
# the only recursive delete in this script: keep it inside the workspace's crates/
if (-not $dst.StartsWith((Join-Path $wsRoot 'crates') + [IO.Path]::DirectorySeparatorChar,
                         [StringComparison]::OrdinalIgnoreCase)) {
    throw "refusing to rebuild a target outside the workspace crates/: $dst"
}
$vendoredDoc = Join-Path $dst 'VENDOR.md'
$docBackup = Join-Path ([IO.Path]::GetTempPath()) ("revendor-VENDOR-{0}.md" -f [guid]::NewGuid())

function Convert-ToNative([string]$Rel) { $Rel -replace '/', [IO.Path]::DirectorySeparatorChar }

# Is this path the mod.rs we generate? The provider hands back its own spelling
# (a drive-root cwd yields E:/...), so compare case-insensitively with normalized
# separators: a silent mismatch would run the rewrite pass over the generated mod.rs
# and still print a self-consistent file count.
function Test-GeneratedModRsPath([string]$Path) {
    $a = ($Path -replace '/', [IO.Path]::DirectorySeparatorChar)
    $b = ($modRsPath -replace '/', [IO.Path]::DirectorySeparatorChar)
    return $a -ieq $b
}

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
    # 2) rebuild src/** except lib.rs (mirrored to mod.rs below), plus the extras.
    #    VENDOR.md is not upstream output — park it outside $dst, restore afterwards.
    $srcRels = @(Get-UpstreamSrcFiles)
    $hasDoc = Test-Path -LiteralPath $vendoredDoc
    $extraNote = ($pkg.extra | ForEach-Object { " + $($_.up) -> $($_.to)" }) -join ''
    Write-Host "[2] replacing $dst with $($srcRels.Count) files from src/$extraNote"
    if ($DryRun) {
        if ($hasDoc) { Write-Host '    VENDOR.md preserved (dry run: nothing copied or deleted)' }
    } else {
        if ($hasDoc) { Copy-Item -LiteralPath $vendoredDoc -Destination $docBackup -Force }
        if (Test-Path -LiteralPath $dst) { Remove-Item -LiteralPath $dst -Recurse -Force }
        $copies = @($srcRels | ForEach-Object { @{ up = $_; to = (Join-Path $dst (Convert-ToNative ($_ -replace '^src/', ''))) } }) +
            @($pkg.extra | ForEach-Object { @{ up = $_.up; to = Join-Path $wsRoot $_.to } })
        foreach ($c in $copies) {
            New-Item -ItemType Directory -Force -Path (Split-Path $c.to) | Out-Null
            Copy-Item -LiteralPath (Join-Path $Repo (Convert-ToNative $c.up)) -Destination $c.to -Force
        }
        if (-not $hasDoc) {
            Write-Host "    no VENDOR.md yet: write one before committing (see $($pkg.name) runbook)"
        }
    }

    # 3) lib.rs -> mod.rs: fixed vendoring header + upstream body
    $libLines = Get-UpstreamLines 'src/lib.rs'
    $firstMod = ($libLines | Select-String -Pattern '^(pub )?mod ' | Select-Object -First 1).LineNumber
    if (-not $firstMod) { throw 'upstream lib.rs: no module declarations found' }
    $body = Convert-VendoredText ($libLines[($firstMod - 1)..($libLines.Count - 1)] -join "`n")
    $header = $pkg.header
    # The header is a here-string IN THIS FILE, so its line endings are whatever the
    # checkout gave us: with core.autocrlf=true the working copy is w/crlf (git
    # ls-files --eol) and the CRs would leak into every generated mod.rs. Upstream body
    # and docs come from Get-UpstreamLines joined with `n, so the header is the only
    # non-deterministic part. Vendored output must not depend on how this script was
    # checked out.
    $header = $header -replace "`r`n", "`n"
    if ($header -match '__VERSION__') { $header = $header -replace '__VERSION__', $pkg.version }
    $modRsPath = Join-Path $dst 'mod.rs'
    if ($pkg.keepDocs) {
        $docEnd = 0
        while ($docEnd -lt $libLines.Count -and $libLines[$docEnd] -match '^//!') { $docEnd++ }
        if (-not $docEnd) { throw "upstream lib.rs: no leading //! module doc block, but $($pkg.name) is marked keepDocs" }
        if ($docEnd -lt $firstMod - 1) {
            # anything between the doc block and the first `mod` would be dropped by
            # this rule; that is a table decision, not something to swallow silently
            $dropped = @($libLines[$docEnd..($firstMod - 2)] | Where-Object { $_ -notmatch '^\s*$' })
            if ($dropped.Count) {
                throw "upstream lib.rs lines $($docEnd + 1)-$($firstMod - 1) hold non-doc content ('$($dropped[0])') that this rule would drop; decide explicitly (keepDocs row) instead of losing it"
            }
        }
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
        Set-Content -LiteralPath $modRsPath -Value $modRs -NoNewline -Encoding utf8NoBOM
    }

    # 4) mechanical path rewrite. Only the generated mod.rs is exempt (step 3 already
    #    applied the rules to its body and docs); upstream sub-module mod.rs files,
    #    like weixin_agent/api/mod.rs, are rewritten like any other file.
    $rules = ($pkg.rewrite | ForEach-Object { "'$($_.from)' -> '$($_.to)'" }) -join ', '
    if ($DryRun) {
        Write-Host "[4] rewrite $($srcRels.Count + @($pkg.extra).Count) files (generated mod.rs excluded): $rules"
    } else {
        $files = @(Get-ChildItem $dst -Recurse -Filter '*.rs' |
            Where-Object { -not (Test-GeneratedModRsPath $_.FullName) }) +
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
    # VENDOR.md goes back here, not in the try body: if the rebuild threw after the
    # wipe (a locked path, a missing extra) the backup in $env:TEMP is the only copy
    # left, and deleting it before the restore is exactly the loss C1 is about.
    if (Test-Path -LiteralPath $docBackup) {
        New-Item -ItemType Directory -Force -Path $dst | Out-Null
        Copy-Item -LiteralPath $docBackup -Destination $vendoredDoc -Force
        Remove-Item -LiteralPath $docBackup -Force
        Write-Host '    VENDOR.md preserved'
    }
}

# 6) reminder: update VENDOR.md's baseline row + delta list if the rev changed
if ($DryRun) {
    Write-Host 'dry run complete — nothing was written. planned follow-up:'
} else {
    Write-Host 'done. follow-up checklist:'
}
$verNote = if ($pkg.ContainsKey('version')) { ", and tools/revendor.ps1's version row (now $($pkg.version))" } else { '' }
Write-Host "  1. update $(Split-Path $dst -Leaf)\VENDOR.md (preserved by this script): baseline = $baseline, date$verNote"
Write-Host @'
  2. git diff — the diff must contain ONLY the deltas listed in VENDOR.md; any
     unexplained hunk means upstream changed: re-read VENDOR.md. Deltas recorded
     there as manual steps (e.g. let-chain, TLS provider gating) are re-applied by hand.
'@
foreach ($c in $pkg.check) { Write-Host "  3. $($c -replace '\{crate\}', $pkg.crate)" }
