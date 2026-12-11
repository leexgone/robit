# 统一检出为 LF（EOL 钉死）设计

- **日期**：2026-12-11
- **状态**：已批准（方案 A）
- **背景触发点**：v0.13.0 发版收尾时，`tools/tests/revendor-package-table.ps1` 在同一份树上从 0 FAIL 翻成 6 FAIL。根因不是内容漂移，而是检出方向把 LF 又 smudge 成 CRLF。

## 意图与为什么

本仓库 `core.autocrlf=true` 且（此前）没有 EOL 规则，于是**同一份提交在不同机器、甚至同一台机器的不同检出状态下，工作区行尾不同**。这带来两类真实伤害：

1. **假缺陷**：任何做字节比较的工具（vendoring 门禁、`git diff --no-index`、快照测试）都会把 git 的行尾转换读成内容差异。已付过一次代价（见背景）。
2. **平台分叉**：CI 跑在 Linux，拿到的天然是 LF 且全绿；Windows 开发机拿到 CRLF。也就是说**LF 才是这个项目被真正验证过的那份形态**，钉 LF 是让 Windows 向 CI 看齐，而不是引入新分叉。

## 现状实测（2026-12-11，`main` @ `aec79f4`）

| 事实 | 数值 |
| --- | --- |
| 跟踪文件 | 313 |
| 索引行尾 | `i/lf` **263** / `i/-text` 50（全是 PNG 图标，`text=auto` 已自动识别） |
| 工作区行尾 | `w/crlf` 254 / `w/-text` 50 / `w/lf` 9 |
| 索引里有 CRLF 的文件 | **0** ⇒ `git add --renormalize` 是 no-op，**不改任何 blob、不重写历史** |
| 已有 `.gitattributes` | 存在，但只有一行 `linguist-vendored`，EOL 完全空白（`git ls-files --eol` 的 `attr/` 列全空） |
| 需要 CRLF 的文件 | `.bat`/`.cmd` **0 个**；4 个 `.ps1` 在 LF 下正常（pwsh 7 与 Windows PowerShell 5.1 都吃 LF） |
| 源码里依赖物理 CRLF 的地方 | **0 处**。16 处 `\r\n` 全是字符串字面量内的转义序列，与检出无关 |

## 方案：钉什么

**采用 A：一条全局规则 + 一次性工作区刷新。**

```gitattributes
* text=auto eol=lf
```

`text=auto` 保持既有的二进制自动识别（那 50 个图标本来就分对了），`eol=lf` 覆盖 `core.autocrlf` 的检出方向——属性优先于个人配置，所以这条规则对**每个克隆**生效，不依赖各人机器设置。

**否掉的两条**：

- **B 按扩展名逐条钉**（`*.rs eol=lf` / `*.png binary` / …）：更"显式"，代价是约 20 行需要随新扩展名长期维护的规则，而需要它保护的那件事（区分文本与二进制）`text=auto` 已经做对了。为不存在的 `.bat` 预先写 `eol=crlf` 属于给没发生的问题上保险。
- **C 只让各人配 `core.autocrlf=false`**：零仓库改动，但**不传播**——换一台机器、换一个人，门禁假阳性就再来一次。问题的形状正是"机器之间的差异"，用不共享的本地配置去修它，等于不修。

## 执行步骤

1. `.gitattributes` 顶部加 `* text=auto eol=lf`（带一句为什么）。
2. `git ls-files --eol` 确认 `attr/` 列出现 `text=auto eol=lf`。
3. `git add --renormalize .` 后看 `git status`：**必须为空**，这是"索引已是 LF"的可执行证明；若非空即为意外发现，停下来查。
4. 刷新工作区（此时树必须干净）：`git checkout-index -a -f`——只按新属性重写**已跟踪**文件，不碰 `target/`、`.superpowers/` 等未跟踪内容。
5. 复测：`w/crlf` 计数应为 0（除 50 个二进制）；`git status` 仍干净。
6. 回归验证：`cargo test --workspace`、`tools/tests/revendor-package-table.ps1`、`cargo fmt --all -- --check` 的 hunk 数前后对比。
7. 提交并推 `main`。**不打 tag**——不触发新一轮发布。

## 保留与不做

- **保留** 已在 `881a786` 落地的两处防线：`tools/revendor.ps1` 的 header LF 归一、门禁 `Compare-Files` 的 CR 忽略。它们现在是纵深防御——别人在不遵守属性的环境里（手工拷贝、解压 zip、别的 VCS）仍会造出 CRLF，那时这两处仍要能扛住；成本近于零。
- **不做** 真实格式债的清扫。钉完 LF 后 `cargo fmt --all -- --check` 仍是 **545 hunks / 63 个文件，一个不少**。本文初稿写过"约降到 120–140"，那个估计是**错的**，错因见文末「订正」。用字面量路径重测：同一份文件的 LF 副本与 CRLF 副本，rustfmt 报的 hunk 数**完全相等**（`agent.rs` 62=62、`context/report.rs` 23=23、`robit-ai/config.rs` 4=4）——行尾对 rustfmt 的判定毫无影响，这 545 条全是发版前就存在的代码风格欠债，横跨 core 文件。留作独立一轮，并需与 `.rustfmt.toml` 里 `exclude`/`imports_granularity` 一类 **nightly-only 选项在 stable 下失效** 的问题一起考虑（`Warning: Unknown configuration option \`exclude\`` 至今每次 `cargo fmt` 都会打出来）。
- **不做** 全仓 `git filter-repo` 式历史改写：索引本来就是 LF，没有东西要改。

## 影响面

- **其他 6 条开着的工作分支**：它们各自索引里的 blob 同样是 LF，属性对它们是纯检出侧的变化，合并/变基到 `main` 后不会产生 EOL 噪声。
- **既有产物**：`v0.13.0` 已发布、已进 crates.io，本次改动不影响它；若要带上这个属性，随下一次发版自然生效。

## 实施后记录（同一天）

刷新工作区时发现 `git checkout-index -a -f` **不会重写已存在且被索引 stat 缓存认为最新的文件**（实测 `.gitignore` 带 `-f` 跑完仍 CR=42；删掉文件再跑才变 LF）。所以真正生效的序列是：删除全部已跟踪文件 → `git checkout-index -a`。结果 `w/crlf` 254 → **0**，`w/lf` 264，二进制 50 个逐字节不变（PNG 与工作树外参照哈希相同）。

刷完 `git status` 一度列出 253 个 ` M`，而 `git diff` 报 **0 个文件改动**、`.gitignore` 的 clean 哈希 `97a8421f…` 与其索引 blob 完全相同——这是 racily-clean 的 stat 缓存条目（索引里仍记着旧 `size: 1156`，磁盘是 1114），不是内容漂移。`git add -u` 重记 stat 后归零：**暂存 0 个文件、status 全干净**，即全仓每个文件的 clean 哈希都等于其 blob，内容零漂移。

## 订正：设计阶段那个"八成 hunk 是 CRLF"的结论作废

我当时从 `cargo fmt --all -- --check` 的输出里取路径做逐文件对照，而那些路径形如 `\\?\E:\Github\robit\...`。PowerShell 的 `?` 是**单字符通配符**，`Resolve-Path` / `Test-Path` 因此解析到了别的东西，产出过"63 行的 `lib.rs` 报 339 个 hunk"这种算术上不可能的数字。教训：把工具输出里的路径交给 PowerShell，必须用 `-LiteralPath`，或先剥掉 `\\?\` 前缀。

门禁那部分结论**不受影响**，它靠的是直接测量而非这组路径：`LICENSE` 删除后重检出 `bytes 11545→11344 / CR 201→0`；刷新前 `git ls-files --eol` 全程显示 `i/lf w/crlf`；且 `tools/` 在合并前后逐字节相同却导致门禁从 0 FAIL 变 6 FAIL。也就是说——**vendoring 门禁确实是 CRLF 的受害者，rustfmt 完全不是**，两件事当初被我混在同一个"行尾脏"的直觉里。
