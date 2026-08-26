# zusage

统计你机器上 CLI 工具的**使用频率与使用时间分布**——包括 cargo、Homebrew、Go 安装的二进制，以及你手动添加的任何工具——并且支持**跨机器汇总**。

- **零配置回溯**：首次运行即可解析你现有的 zsh / bash / fish 历史。
- **别名感知**：自动读取 rc 文件里的 `alias` 定义，`gs` 计入 `git`（目标工具即使不在任何 bin 目录也会自动跟踪）；手动 `zusage add 名字 --alias-of 目标` 可覆盖。
- **实时精确**：可选装零 fork 的 shell 钩子逐条记录命令，可选装后台代理（launchd / systemd / cron）持续拉取历史增量，即使很久不打开工具数据也不丢。
- **历史 diff 快照**：zusage 为每个历史文件维护读取游标，把新增（diff）事件永久保存到自己的存储里——shell 历史轮转截断不再影响统计。
- **多机汇总**：每条事件都带 host 标识；把别的机器的 `events.log` 拷过来 `zusage import` 即合并，随处可按机器过滤。
- **体检（doctor）**：检查你的历史配置（时间戳、容量、去重、histappend…）并可选一键修复。
- **TUI + 纯文本**：ratatui 表格 + sparkline + 图表（时间线 / 小时分布 / 星期分布），或可脚本化的 `list`/`stats` 文本输出（ASCII 柱状图）。

## 安装

```sh
cargo install --path .
```

## 快速开始

```sh
zusage scan      # 发现工具（cargo/brew/go）+ 捕获历史，一次即可
zusage           # TUI：工具表格 + 每个工具的图表
zusage doctor    # 检查历史配置
```

要获得精确无遗漏的追踪，建议安装 shell 钩子与后台代理：

```sh
zusage hook install    # 每条命令实时记录（zsh 下零 fork）
zusage agent install   # 每 10 分钟经 launchd/systemd/cron 拉取历史增量
```

## 数据来源与正确性

| 来源 | 捕获内容 | 时间戳 |
|---|---|---|
| shell 历史（zsh/bash/fish） | 回溯存量 | 视 shell 配置 |
| 钩子收件箱（usage.log） | 每条命令实时 | 必有 |
| 后台代理 | 不打开工具时也持续拉取增量 | 同历史 |

去重采用「(host, tool) 水位线（已合并最大时间戳）+ 无时间戳命令多重集精确去重」，因此全量重读、截断恢复、重复 import 都不会重复计数。钩子 + 代理让工具对「长期不打开」这一场景天然健壮。

## 存储

```
macOS:   ~/Library/Application Support/zusage/
Linux:   ~/.local/share/zusage/
├── tools.json             工具注册表（自动发现 + 手动 + 别名）
├── stats.json             按 host 的聚合：日桶、24h/7d 分布
├── events.log             捕获事件（jsonl、带 host、自动压缩）
└── local/                 纯本地状态（host id、历史游标）——不参与复制
```

可用 `ZUSAGE_DATA_DIR`、`ZUSAGE_LOG`、`ZUSAGE_HOST_ID`、`ZUSAGE_HOSTNAME`、`ZUSAGE_CARGO_BIN` / `ZUSAGE_BREW_BIN` / `ZUSAGE_GO_BIN` 覆盖路径。

## CLI

```
zusage                            TUI（表格 + 图表）
zusage scan                       重扫工具 + 捕获新历史
zusage capture [FILE] [--host X]  增量捕获；或导入外机历史文件
zusage list [--sort uses|name|last|source] [--host X] [--source cargo|brew|go|manual]
zusage stats <工具> [--days N] [--host X]
zusage add <名称> [--path P] [--alias-of T]    # 手动工具与别名
zusage remove <名称>
zusage import <events.log|stats.json>   合并他机数据（幂等）
zusage hook install|uninstall [--shell zsh|bash|fish]
zusage agent install|uninstall|status [--interval N]
zusage doctor [--apply]
```

### 跨机器汇总

```sh
# 机器 B（代理一直在捕获）
scp B:~/.local/share/zusage/events.log .

# 机器 A
zusage import events.log     # 此后总计含 B；TUI 按 m / --host 过滤
```

## TUI 按键

- 列表：`j/k` 移动 · `Enter` 详情 · `s` 排序 · `f` 来源过滤 · `m` 机器过滤 · `r` 重扫 · `n` 添加 · `d` 删除 · `h` 帮助 · `q` 退出
- 详情：`Tab`/`1-4` 切换页 · `[`/`]` 调整时间窗 · `j/k` 滚动 · `Esc` 返回

## 开发

```sh
cargo fmt && cargo clippy --all-targets -- -D warnings
cargo test                        # 单元 + CLI 集成测试
./scripts/check-coverage.sh       # 强制行覆盖率 ≥ 95%
```

模块结构与约定见 `AGENTS.md`。CI 在 Linux + macOS 上跑 fmt/clippy/测试，并设覆盖率门禁 ≥95%。

### 发布版本

没有发布机器人——每次提交后由你决定何时发版：

```sh
./scripts/bump-version.sh   # 语义版本递增（feat!→major/0.x-minor，feat→minor，其余→patch）+ 打 vX.Y.Z tag + push
```

推送 `v*` tag 会构建发布二进制并发布到 crates.io。

## %s

热路径由两层保障：

- `tests/perf.rs` — 真实规模下的回归预算（10 万行历史、数万事件、一帧 TUI），随 `cargo test` 运行。
- `benches/bench.rs` — criterion 精确测量：`cargo bench`。

参考数据（release 构建，Apple Silicon）：

| 负载 | 耗时 |
|---|---|
| 解析 zsh / bash / fish / hook，10 万行 | 3–8 ms |
| 匹配 10 万条命令（含别名与管道） | ~12 ms |
| 聚合 5 万事件 | ~24 ms |
| 空闲捕获（无变化、零写入） | ~8 ms |
| TUI 一帧（120×40） | ~1.6 ms |

shell 钩子每条命令 < 50 µs（zsh 下零子进程 fork）。
