<#
.SYNOPSIS
    Script-level assertions for tools/revendor.ps1: the package table, -DryRun's
    no-write guarantee, the local-directory (crates.io) import path, VENDOR.md
    preservation, and the mod.rs generation/rewrite rules. Plain pwsh, no Pester.

.USAGE
    pwsh -File tools/tests/revendor-package-table.ps1
    # exit 0 = no FAIL. A missing upstream fixture is reported as SKIP and the run
    # ends with "degraded: N skipped" — the skipped comparisons did NOT run.

.NOTES
    Nothing outside $env:TEMP is written: every non-dry phase runs the script with a
    stub workspace root, so the real vendored trees are only read/compared.
#>
$ErrorActionPreference = 'Continue'
$script:failed = 0
$script:skipped = 0

function Assert([bool]$Ok, [string]$What, [string]$Detail = '') {
    if ($Ok) { Write-Host "  ok    $What" }
    else {
        Write-Host "  FAIL  $What" -ForegroundColor Red
        if ($Detail) { Write-Host '        ---- output ----' -ForegroundColor DarkGray; Write-Host $Detail -ForegroundColor DarkGray }
        $script:failed++
    }
}
function Skip([string]$What) {
    Write-Host "  skip  $What" -ForegroundColor Yellow; $script:skipped++
}

$revendor = (Resolve-Path (Join-Path $PSScriptRoot '..\revendor.ps1')).Path
$wsRoot = (Resolve-Path (Join-Path $PSScriptRoot '..\..\')).Path
$tmp = Join-Path $env:TEMP "revendor-package-table-$PID"
# last single-package revision of tools/revendor.ps1 (the wechat behaviour pin, [5])
$legacyRev = '97928ce'

# Manifest of a tree: relative path + sha256 (+ mtime, which catches a rewrite that
# kept the bytes). -HashOnly drops mtime so two directories can be compared.
function Get-Manifest([string]$Root, [switch]$HashOnly) {
    if (-not (Test-Path -LiteralPath $Root)) { return "<missing:$Root>" }
    (Get-ChildItem -LiteralPath $Root -Recurse -File -Force | Sort-Object FullName | ForEach-Object {
        $rel = $_.FullName.Substring($Root.Length + 1)
        $hash = (Get-FileHash $_.FullName -Algorithm SHA256).Hash
        if ($HashOnly) { '{0} {1}' -f $rel, $hash } else { '{0} {1} {2}' -f $rel, $hash, $_.LastWriteTimeUtc.Ticks }
    }) -join "`n"
}

function New-StubWorkspace([string]$Root, [string]$Crate) {
    New-Item -ItemType Directory -Force (Join-Path $Root "crates\$Crate\vendor-licenses") | Out-Null
    Set-Content -LiteralPath (Join-Path $Root 'Cargo.toml') -Value '# stub workspace root: nothing real is written here'
}

function Invoke-Revendor([string]$Cwd, [string[]]$Params, [string]$Script = $revendor) {
    Push-Location -LiteralPath $Cwd
    try {
        $out = & pwsh -NoProfile -File $Script @Params 2>&1 | Out-String
        @{ Code = $LASTEXITCODE; Out = $out }
    } finally { Pop-Location }
}

# Compare two files by content. Same = EOL-insensitive digest equality (see
# Get-CrStrippedHash); Text = unified diff through git, diagnostics only. NOTE: that
# diff is blind under core.autocrlf — never assert on it, only on Same.
function Compare-Files([string]$A, [string]$B) {
    if ((Test-Path -LiteralPath $A) -and (Test-Path -LiteralPath $B)) {
        $same = (Get-CrStrippedHash $A) -eq (Get-CrStrippedHash $B)
    } else { $same = $false }
    $d = & git -C $wsRoot -c core.safecrlf=false diff --no-index -U1 -- $A $B 2>&1 | Out-String
    @{ Same = $same; Text = $d }
}

# Drop 1-based inclusive line ranges from a line array. $Key picks which side of a
# registered delta span to cut ('hand' or 'replay'), so two files that differ only
# inside the registered spans come out identical.
function Cut-Lines([string[]]$Lines, $Regions, [string]$Key) {
    $drop = New-Object bool[] $Lines.Count
    foreach ($r in $Regions) {
        $span = $r.$Key
        for ($i = [Math]::Max(1, $span[0]); $i -le [Math]::Min($Lines.Count, $span[1]); $i++) {
            $drop[$i - 1] = $true
        }
    }
    $out = New-Object System.Collections.Generic.List[string]
    for ($i = 0; $i -lt $Lines.Count; $i++) { if (-not $drop[$i]) { $out.Add($Lines[$i]) } }
    return $out.ToArray()
}

# Byte-level twin of Cut-Lines for manual-delta files. Task 12 review round (C-1):
# the normalisation lives at the BYTE layer, not the string layer — reading raw
# bytes means a leading BOM and any non-UTF-8 bytes reach the hash verbatim
# instead of being decoded away (Get-Content -Raw would silently turn both sides'
# invalid bytes into U+FFFD and mask their difference). Only the 0x0D of a CRLF
# pair is removed: blobs are `i/lf` (git ls-files --eol, measured 2026-12-12) and
# a core.autocrlf=true checkout rewrites the working tree to `w/crlf`, so that
# one conversion is machine-dependent; everything else — stray lone CRs, old-Mac
# endings, trailing blank lines, the final newline, every content byte — stays
# pinned by the digest.
function Convert-CrlfToLf([byte[]]$Bytes) {
    $out = New-Object System.Collections.Generic.List[byte]
    for ($i = 0; $i -lt $Bytes.Length; $i++) {
        if ($Bytes[$i] -eq 0x0D -and $i + 1 -lt $Bytes.Length -and $Bytes[$i + 1] -eq 0x0A) { continue }
        $out.Add($Bytes[$i])
    }
    return $out.ToArray()
}

# Digest of a file with only the CR of CRLF pairs removed — the same single
# machine-dependent variable the region hashes below already normalise for. Needed
# because the hand-vendored tree arrives here as a core.autocrlf=true checkout
# (git ls-files --eol: i/lf w/crlf) while the replay copies LF bytes straight out of
# the cargo registry: a raw Get-FileHash compares git's line-ending conversion, not
# the vendoring output. Still a BYTE-layer digest, so BOM and non-UTF-8 bytes reach
# the hash verbatim; stray lone CRs, trailing blank lines and the final newline stay
# pinned.
function Get-CrStrippedHash([string]$Path) {
    $sha = [Security.Cryptography.SHA256]::Create()
    try {
        [BitConverter]::ToString($sha.ComputeHash((Convert-CrlfToLf ([IO.File]::ReadAllBytes($Path))))).Replace('-', '')
    } finally { $sha.Dispose() }
}

# Split at 0x0A keeping the terminator on each line (plus the unterminated tail
# line if any — that is exactly the "missing final newline" the line array
# cannot see), drop the registered 1-based spans, return the kept bytes.
function Remove-RegionsBytes([byte[]]$Bytes, $Regions, [string]$Key) {
    $segs = New-Object System.Collections.Generic.List[byte[]]
    $start = 0
    for ($i = 0; $i -lt $Bytes.Length; $i++) {
        if ($Bytes[$i] -eq 0x0A) {
            $seg = New-Object byte[] ($i - $start + 1)
            [Array]::Copy($Bytes, $start, $seg, 0, $seg.Length)
            $segs.Add($seg); $start = $i + 1
        }
    }
    if ($start -lt $Bytes.Length) {
        $seg = New-Object byte[] ($Bytes.Length - $start)
        [Array]::Copy($Bytes, $start, $seg, 0, $seg.Length)
        $segs.Add($seg)
    }
    $drop = New-Object bool[] $segs.Count
    foreach ($r in $Regions) {
        $span = $r.$Key
        for ($i = [Math]::Max(1, $span[0]); $i -le [Math]::Min($segs.Count, $span[1]); $i++) {
            $drop[$i - 1] = $true
        }
    }
    $out = New-Object System.Collections.Generic.List[byte]
    for ($i = 0; $i -lt $segs.Count; $i++) {
        if (-not $drop[$i]) { foreach ($b in $segs[$i]) { $out.Add($b) } }
    }
    return $out.ToArray()
}

$clone = $null   # synthetic weixin-agent git clone, reused by phase [5]

try {
    New-Item -ItemType Directory -Force -Path $tmp | Out-Null
    $watch = @('feishu', 'wechat') | ForEach-Object { Join-Path $wsRoot "crates\robit-$_" }
    $before = ($watch | ForEach-Object { Get-Manifest $_ }) -join "`n"

    Write-Host "`n[1] unknown -Package must exit non-zero and list the vendored packages"
    $r = Invoke-Revendor $wsRoot @('-Package', 'bogus', '-DryRun')
    Assert ($r.Code -ne 0) "bogus package exits non-zero (exit $($r.Code))"
    Assert ($r.Out -match 'wechat-agent' -and $r.Out -match 'feishu-ws') 'output names the available packages'

    Write-Host "`n[2] feishu-ws: local directory import (no git metadata), -DryRun writes nothing"
    $feishuUp = Get-ChildItem "$env:USERPROFILE\.cargo\registry\src\*\feishu-ws-0.1.0" -Directory |
        Select-Object -First 1
    if (-not $feishuUp) {
        Skip 'feishu-ws 0.1.0 unpacked source not found in the cargo registry'
    } else {
        $r = Invoke-Revendor $wsRoot @('-Package', 'feishu-ws', '-Repo', $feishuUp.FullName, '-DryRun')
        Assert ($r.Code -eq 0) "dir import dry-run exits 0 (exit $($r.Code))" $r.Out
        foreach ($n in 1..5) { Assert ($r.Out -match "\[$n\]") "dry-run prints step [$n]" }
        Assert ($r.Out -match 'module doc') 'dry-run reports that the upstream module doc block is kept'
        Assert ($r.Out -match 'VENDOR\.md preserved') 'dry-run says it keeps VENDOR.md'
        Assert ((($watch | ForEach-Object { Get-Manifest $_ }) -join "`n") -eq $before) `
            'dry-run wrote nothing under crates/robit-{feishu,wechat}'
    }

    Write-Host "`n[3] wechat-agent stays the default package; a git dry-run must not check out"
    $weixinUp = Get-ChildItem "$env:USERPROFILE\.cargo\registry\src\*\weixin-agent-0.3.0" -Directory |
        Select-Object -First 1
    if (-not $weixinUp) {
        Skip 'weixin-agent unpacked source not found in the cargo registry'
    } else {
        $clone = Join-Path $tmp 'weixin-upstream'
        New-Item -ItemType Directory -Force -Path $clone | Out-Null
        Copy-Item (Join-Path $weixinUp.FullName 'src') $clone -Recurse -Force
        Copy-Item (Join-Path $weixinUp.FullName 'LICENSE') $clone -Force
        & git -C $clone -c init.defaultBranch=main init --quiet
        & git -C $clone -c core.safecrlf=false add -A
        & git -C $clone -c core.safecrlf=false -c user.email=probe@example.com -c user.name=probe commit --quiet -m baseline
        & git -C $clone checkout --quiet -b delta
        Add-Content -LiteralPath (Join-Path $clone 'src\lib.rs') -Value '// delta branch only'
        & git -C $clone -c core.safecrlf=false add -A
        & git -C $clone -c core.safecrlf=false -c user.email=probe@example.com -c user.name=probe commit --quiet -m delta
        & git -C $clone checkout --quiet main
        $cloneBefore = Get-Manifest $clone

        $r = Invoke-Revendor $wsRoot @('-Repo', $clone, '-DryRun')
        Assert ($r.Code -eq 0) "no-arg dry-run exits 0 (exit $($r.Code))" $r.Out
        Assert ($r.Out -match 'weixin_agent') '-Package defaults to wechat-agent'
        Assert ($r.Out -notmatch 'module doc') 'wechat path keeps the legacy mod.rs rule'
        $head = (& git -C $clone rev-parse --abbrev-ref HEAD).Trim()
        Assert ($head -eq 'main') "clone still on its original branch ($head)"
        Assert ((Get-Manifest $clone) -eq $cloneBefore) 'dry-run left the clone working tree untouched'
        Assert ((($watch | ForEach-Object { Get-Manifest $_ }) -join "`n") -eq $before) `
            'dry-run wrote nothing under crates/robit-{feishu,wechat}'
    }

    Write-Host "`n[4] replay: script output vs the hand-vendored tree (deltas from VENDOR.md only)"
    if (-not $feishuUp) {
        Skip 'replay needs the feishu-ws unpacked source'
    } else {
        $sb = Join-Path $tmp 'sandbox'
        $sbSrc = Join-Path $sb 'crates\robit-feishu\src'
        New-Item -ItemType Directory -Force -Path $sbSrc | Out-Null
        Set-Content -LiteralPath (Join-Path $sb 'Cargo.toml') -Value '# stub workspace root: replay sandbox'
        Copy-Item (Join-Path $wsRoot 'crates\robit-feishu\src\feishu_ws') $sbSrc -Recurse -Force
        Copy-Item (Join-Path $wsRoot 'crates\robit-feishu\src\fake_feishu.rs') $sbSrc -Force
        Copy-Item (Join-Path $wsRoot 'crates\robit-feishu\vendor-licenses') `
            (Join-Path $sb 'crates\robit-feishu') -Recurse -Force
        # controller ruling: the script must NEVER write a crate's src/lib.rs (the
        # #[rustfmt::skip] guard on the vendored `mod` lives there, robit-owned)
        Set-Content -LiteralPath "$sbSrc\lib.rs" -Value '// sentinel: not a vendored artifact'
        $vendorMd = "$sbSrc\feishu_ws\VENDOR.md"
        $treeBefore = Get-Manifest "$sbSrc\feishu_ws"
        $vendorStamp = (Get-Item -LiteralPath $vendorMd).LastWriteTimeUtc.Ticks
        $vendorHash = (Get-FileHash -LiteralPath $vendorMd).Hash

        $bad = Invoke-Revendor $sb @('-Package', 'feishu-ws', '-Repo', "$tmp\no-such-upstream")
        Assert ($bad.Code -ne 0) "a missing upstream exits non-zero (exit $($bad.Code))" $bad.Out
        Assert ((Get-Manifest "$sbSrc\feishu_ws") -eq $treeBefore) `
            'a failed import leaves the vendored tree untouched (preflight before any wipe)'

        $r = Invoke-Revendor $sb @('-Package', 'feishu-ws', '-Repo', $feishuUp.FullName)
        Assert ($r.Code -eq 0) "replay exits 0 (exit $($r.Code))" $r.Out
        Assert ((Get-Content -Raw "$sbSrc\lib.rs").StartsWith('// sentinel')) 'src/lib.rs untouched by the replay'
        Assert ((($watch | ForEach-Object { Get-Manifest $_ }) -join "`n") -eq $before) `
            'replay only wrote inside the TEMP sandbox'
        # C1: VENDOR.md is robit's own record (baseline + deltas + runbook) and may
        # carry uncommitted edits when a re-vendor starts — it must survive the wipe.
        Assert ($r.Out -match 'VENDOR\.md preserved') 'replay reports that VENDOR.md is preserved'
        Assert ((Test-Path -LiteralPath $vendorMd) -and (Get-FileHash -LiteralPath $vendorMd).Hash -eq $vendorHash) `
            'VENDOR.md still there and byte-identical after the replay'
        Assert ((Test-Path -LiteralPath $vendorMd) -and
            (Get-Item -LiteralPath $vendorMd).LastWriteTimeUtc.Ticks -eq $vendorStamp) `
            'VENDOR.md mtime preserved (round-tripped, not regenerated)'

        # mod.rs: Task 12 (Step 8.5) aligned the hand-vendored header with the
        # script template (`module-wide`), and the template was already aligned —
        # the one-line wording difference this gate used to exempt no longer
        # exists, so nothing but content is compared (EOL excepted, see
        # Get-CrStrippedHash: the hand side is a w/crlf checkout, the replay LF).
        $d = Compare-Files "$sbSrc\feishu_ws\mod.rs" "$wsRoot\crates\robit-feishu\src\feishu_ws\mod.rs"
        Assert $d.Same `
            'mod.rs = vendoring header + upstream doc block (delta 1) + body, byte-identical to the replay'

        foreach ($f in @(
                @{ gen = "$sbSrc\feishu_ws\error.rs"; hand = "$wsRoot\crates\robit-feishu\src\feishu_ws\error.rs"; why = 'error.rs has no delta' },
                @{ gen = "$sbSrc\feishu_ws\frame.rs"; hand = "$wsRoot\crates\robit-feishu\src\feishu_ws\frame.rs"; why = 'frame.rs has no delta' },
                @{ gen = "$sb\crates\robit-feishu\vendor-licenses\feishu-ws-LICENSE-MIT"; hand = "$wsRoot\crates\robit-feishu\vendor-licenses\feishu-ws-LICENSE-MIT"; why = 'MIT license copy' },
                @{ gen = "$sb\crates\robit-feishu\vendor-licenses\feishu-ws-LICENSE-APACHE"; hand = "$wsRoot\crates\robit-feishu\vendor-licenses\feishu-ws-LICENSE-APACHE"; why = 'Apache license copy' })) {
            $d = Compare-Files $f.gen $f.hand
            Assert $d.Same "zero diff: $([IO.Path]::GetFileName($f.gen)) — $($f.why)"
        }

        # manual deltas (2, 3 and 5) are re-applied by hand by design, so the replay must
        # differ from the hand product there - while differing from UPSTREAM by nothing
        # but the mechanical rules (that is what proves the rule set is complete).
        # `regions` pairs, per delta, the span in the HAND file with the span it replaced
        # in the replay (= upstream + rewrite). They are not guesses: each one is the
        # `git diff --no-index -U0 <replay> <hand>` hunk measured inside this very gate
        # (fake_feishu spans also match `git diff -U0 901872d..HEAD`). A pure deletion on
        # the hand side registers an empty span (@(n, n-1)); Cut-Lines' loop then runs
        # zero times because Max(1, n) > Min(Count, n-1), so deleted lines never leak into
        # the kept side. The kept line COUNT is its own assertion (see below), so the two
        # sides being counted independently is pinned explicitly, not implicitly.
        foreach ($f in @(
                @{ gen = "$sbSrc\feishu_ws\client.rs"; hand = "$wsRoot\crates\robit-feishu\src\feishu_ws\client.rs"; up = "$($feishuUp.FullName)\src\client.rs"; delta = 'delta 2 (let-chain, manual)'; undo = @('crate::feishu_ws::', 'crate::');
                    regions = @(
                        @{ hand = @(421, 428); replay = @(421, 426) }
                    ) },
                @{ gen = "$sbSrc\feishu_ws\tls.rs"; hand = "$wsRoot\crates\robit-feishu\src\feishu_ws\tls.rs"; up = "$($feishuUp.FullName)\src\tls.rs"; delta = 'delta 3 (TLS gating, manual)'; undo = @('crate::feishu_ws::', 'crate::');
                    regions = @(
                        @{ hand = @(6, 10); replay = @(6, 7) },
                        @{ hand = @(31, 32); replay = @(28, 28) },
                        @{ hand = @(35, 34); replay = @(32, 36) }
                    ) },
                # fake_feishu.rs used to be a pure-rewrite file (it was in the zero-diff
                # list above); delta 5 made it a manual one. Its rewrite went through the
                # `feishu_ws::` rule, not the `crate::` one, so the undo differs. The three
                # positional state asserts (hand 204-206) are deliberately NOT inside a
                # region: they must stay verbatim.
                @{ gen = "$sbSrc\fake_feishu.rs"; hand = "$wsRoot\crates\robit-feishu\src\fake_feishu.rs"; up = "$($feishuUp.FullName)\tests\fake_feishu.rs"; delta = 'delta 5 (e2e shutdown timing, manual)'; undo = @('crate::feishu_ws::', 'feishu_ws::');
                    regions = @(
                        @{ hand = @(139, 149); replay = @(139, 139) },
                        @{ hand = @(155, 183); replay = @(145, 146) },
                        @{ hand = @(197, 203); replay = @(160, 163) }
                    ) })) {
            $name = [IO.Path]::GetFileName($f.gen)
            Assert (-not (Compare-Files $f.gen $f.hand).Same) "$name still differs from the hand product ($($f.delta) is not scripted)"
            # undo the rewrite mechanically: whatever is left must be upstream exactly.
            # A stray edit that happens to sit on a rewritten line cannot hide here.
            # -ceq, not -eq: a case-only difference must not read as faithful.
            $undone = (Get-Content -Raw -LiteralPath $f.gen) -replace [regex]::Escape($f.undo[0]), $f.undo[1]
            Assert ($undone -ceq (Get-Content -Raw -LiteralPath $f.up)) `
                "$name is upstream + nothing but the rewrite rule ($($f.delta) is what a human re-applies)"
            if (-not $f.regions) { continue }
            # The constraint the removed zero-diff line used to carry. The two assertions
            # above only constrain the REPLAY (gen != hand is near-always true, and the
            # undo compares gen, never hand), so compare the hand product against the
            # replay after cutting out exactly the registered delta spans from each side.
            # Any edit outside those spans shifts the sequence and fails here.
            $handLines = @(Get-Content -LiteralPath $f.hand)
            $genLines = @(Get-Content -LiteralPath $f.gen)
            $kept = Cut-Lines $handLines $f.regions 'hand'
            $base = Cut-Lines $genLines $f.regions 'replay'
            # Line count first, as its own assertion: a length mismatch is a different
            # failure from a content mismatch and deserves its own message (and it stops
            # the comparison from relying on how -cne treats an out-of-range $null).
            $sameLength = $kept.Count -eq $base.Count
            Assert $sameLength "$name keeps the same line count outside its delta regions" `
                "hand $($kept.Count) lines vs replay $($base.Count) lines"
            if (-not $sameLength) { continue }
            $firstDiff = -1
            for ($i = 0; $i -lt $kept.Count; $i++) {
                # -cne: case-only edits outside the regions must be caught too.
                if ($kept[$i] -cne $base[$i]) { $firstDiff = $i + 1; break }
            }
            Assert ($firstDiff -lt 0) `
                "$name outside its registered delta regions is the replay line-for-line" `
                ("hand $($kept.Count) lines vs replay $($base.Count) lines" + $(
                    if ($firstDiff -gt 0) {
                        "`n  first difference at line $firstDiff`n  hand:   $($kept[$firstDiff - 1])`n  replay: $($base[$firstDiff - 1])"
                    }))
            # Byte-level twin (Task 12 ruling, review round C-1): the line array
            # above drops terminators, so EOL-adjacent / trailing-byte drift OUTSIDE
            # the regions hides from it; and a string-layer twin would decode away
            # BOM bytes and non-UTF-8 bytes alike. Work on raw bytes: strip only the
            # 0x0D of CRLF pairs (the single core.autocrlf checkout variable),
            # drop the regions line-wise, hash the remainder.
            $handKept = Remove-RegionsBytes (Convert-CrlfToLf ([IO.File]::ReadAllBytes($f.hand))) $f.regions 'hand'
            $genKept = Remove-RegionsBytes (Convert-CrlfToLf ([IO.File]::ReadAllBytes($f.gen))) $f.regions 'replay'
            $hk = Join-Path $tmp "kept-$name-hand.bin"
            $gk = Join-Path $tmp "kept-$name-gen.bin"
            [IO.File]::WriteAllBytes($hk, $handKept)
            [IO.File]::WriteAllBytes($gk, $genKept)
            Assert ((Get-FileHash -LiteralPath $hk).Hash -eq (Get-FileHash -LiteralPath $gk).Hash) `
                "$name outside its registered delta regions is the replay byte-for-byte (trailing newline / stray CR / content bytes included; EOL style normalised (i/lf + autocrlf))" `
                ("hand: $((Get-FileHash -LiteralPath $hk).Hash)`n  replay: $((Get-FileHash -LiteralPath $gk).Hash)")
        }

        $gen = Get-ChildItem $sbSrc -Recurse -Filter '*.rs' | Get-Content -Raw
        Assert (@($gen | Where-Object { $_ -match 'crate::(?!feishu_ws::)' }).Count -eq 0) `
            'no un-rewritten bare crate:: paths left in the replayed tree'
        Assert (@($gen | Where-Object { $_ -match '```no_run' }).Count -eq 0) '```no_run became ```ignore (delta 1 scripted)'

        # Fix-round-2 (1): VENDOR.md must survive a throw AFTER the wipe, not only a
        # clean run. Half-broken fixture: src/ present, tests/fake_feishu.rs missing,
        # so the copy loop dies once $dst has already been emptied.
        $halfUp = Join-Path $tmp 'feishu-half'
        Copy-Item $feishuUp.FullName $halfUp -Recurse -Force
        Remove-Item "$halfUp\tests" -Recurse -Force
        $sbFail = Join-Path $tmp 'sandbox-partial-fail'
        $sbFailSrc = Join-Path $sbFail 'crates\robit-feishu\src'
        New-Item -ItemType Directory -Force $sbFailSrc | Out-Null
        Set-Content -LiteralPath (Join-Path $sbFail 'Cargo.toml') -Value '# stub workspace root'
        Copy-Item (Join-Path $wsRoot 'crates\robit-feishu\src\feishu_ws') $sbFailSrc -Recurse -Force
        $failDoc = "$sbFailSrc\feishu_ws\VENDOR.md"
        $failHash = (Get-FileHash -LiteralPath $failDoc).Hash
        $rf = Invoke-Revendor $sbFail @('-Package', 'feishu-ws', '-Repo', $halfUp)
        Assert ($rf.Code -ne 0) "a fixture missing tests/fake_feishu.rs fails loudly (exit $($rf.Code))" $rf.Out
        Assert ((Test-Path -LiteralPath $failDoc) -and (Get-FileHash -LiteralPath $failDoc).Hash -eq $failHash) `
            'VENDOR.md survives a failure in the middle of the rebuild, not just a clean run'

        # Fix-round-2 (2): the generated-mod.rs exemption compares the path the provider
        # hands back with the one we built; separator and case form must not matter.
        $m = [regex]::Match((Get-Content -Raw $revendor), '(?ms)^function Test-GeneratedModRsPath.*?\r?\n\}')
        if (-not $m.Success) {
            Assert $false 'Test-GeneratedModRsPath not found in tools/revendor.ps1 (exemption still compares raw strings?)'
        } else {
            Invoke-Expression $m.Value
            $modRsPath = 'E:\robit\crates\robit-feishu\src\feishu_ws\mod.rs'
            Assert (Test-GeneratedModRsPath 'E:/robit/crates/robit-feishu/src/feishu_ws/mod.rs') `
                'forward-slash path form is still exempted (drive-root cwd reports E:/ on some hosts)'
            Assert (Test-GeneratedModRsPath 'e:\ROBIT\crates\robit-FEISHU\src\feishu_ws\MOD.RS') `
                'case differences are exempted'
            Assert (-not (Test-GeneratedModRsPath 'E:\robit\crates\robit-feishu\src\feishu_ws\api\mod.rs')) `
                'an upstream sub-module mod.rs is NOT exempted'
        }
    }

    Write-Host "`n[5] the wechat path still produces what the single-package script produced"
    if (-not $clone) {
        Skip 'wechat legacy comparison needs the synthetic weixin-agent clone from phase [3]'
    } else {
        $legacy = Join-Path $tmp 'revendor-legacy.ps1'
        & git -C $wsRoot show "${legacyRev}:tools/revendor.ps1" | Set-Content -LiteralPath $legacy -Encoding utf8NoBOM
        # Set-Content joins with CRLF; the repo's working copy is LF, and those CRLFs
        # leak out of the script's here-string header into the mod.rs it generates —
        # which would make this comparison differ on line endings instead of behaviour.
        if (Test-Path -LiteralPath $legacy) {
            (Get-Content -Raw -LiteralPath $legacy) -replace "`r`n", "`n" |
                Set-Content -NoNewline -LiteralPath $legacy -Encoding utf8NoBOM
        }
        if (-not (Test-Path -LiteralPath $legacy) -or (Get-Content -Raw $legacy).Length -lt 500) {
            Skip "could not extract tools/revendor.ps1 at $legacyRev (shallow clone?)"
        } else {
            $trees = @()
            foreach ($side in @{ n = 'legacy'; s = $legacy }, @{ n = 'current'; s = $revendor }) {
                $s = Join-Path $tmp "wechat-$($side.n)"
                New-StubWorkspace $s 'robit-wechat'
                $rr = Invoke-Revendor $s @('-Repo', $clone) -Script $side.s
                Assert ($rr.Code -eq 0) "$($side.n) run exits 0 (exit $($rr.Code))" $rr.Out
                $trees += , (Get-Manifest "$s\crates" -HashOnly)
            }
            Assert ($trees[0] -eq $trees[1]) 'legacy and current scripts write byte-identical wechat output' `
                (Compare-Object ($trees[0] -split "`n") ($trees[1] -split "`n") | Out-String)
            $modRss = @($trees[0] -split "`n" | Where-Object { $_ -match '(^|[\\/])mod\.rs ' })
            Assert ($modRss.Count -eq 8) `
                '8 mod.rs produced: 1 generated from lib.rs + 7 upstream sub-module ones (api/cdn/media/messaging/monitor/qr_login/util)'
        }
    }

    Write-Host "`n[6] upstream sub-module mod.rs gets rewritten too (leaf-name exemption bug)"
    $tiny = Join-Path $tmp 'tiny-upstream'
    New-Item -ItemType Directory -Force "$tiny\src\api" | Out-Null
    @(
        '//! tiny upstream crate root',
        '#![warn(missing_docs)]',
        '',
        'pub mod api;',
        'mod hidden;',
        '',
        'pub use api::Thing;'
    ) | Set-Content -LiteralPath "$tiny\src\lib.rs" -Encoding utf8NoBOM
    'pub use crate::types::Error as ApiError;' | Set-Content -LiteralPath "$tiny\src\api\mod.rs" -Encoding utf8NoBOM
    'pub struct Thing;' | Set-Content -LiteralPath "$tiny\src\hidden.rs" -Encoding utf8NoBOM
    'MIT (tiny fixture)' | Set-Content -LiteralPath "$tiny\LICENSE" -Encoding utf8NoBOM
    $sb6 = Join-Path $tmp 'sandbox-tiny'
    New-StubWorkspace $sb6 'robit-wechat'
    $r6 = Invoke-Revendor $sb6 @('-Package', 'wechat-agent', '-Repo', $tiny)
    Assert ($r6.Code -eq 0) "tiny upstream imports cleanly (exit $($r6.Code))" $r6.Out
    Assert ((Get-Content -Raw "$sb6\crates\robit-wechat\src\weixin_agent\api\mod.rs") -match 'crate::weixin_agent::types::Error') `
        'api/mod.rs was rewritten instead of being exempted as "mod.rs"'
    Assert ((Get-Content -Raw "$sb6\crates\robit-wechat\src\weixin_agent\mod.rs") -match 'pub use api::Thing;') `
        'generated mod.rs carries the upstream body (this package keeps no doc block: keepDocs = false)'
} finally {
    if (Test-Path -LiteralPath $tmp) { Remove-Item -LiteralPath $tmp -Recurse -Force }
}

Write-Host ''
if ($script:failed) {
    Write-Host "$($script:failed) assertion(s) FAILED, $script:skipped skipped" -ForegroundColor Red
    exit 1
}
if ($script:skipped) {
    Write-Host "degraded: no FAIL, but $script:skipped comparison(s) were SKIPPED (missing fixture) — the replay did not run here" -ForegroundColor Yellow
} else {
    Write-Host 'all assertions passed (0 skipped)'
}
exit 0
