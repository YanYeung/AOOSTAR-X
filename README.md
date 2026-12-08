# aoostar-screen

基于 Rust 编写的 **AOOSTAR-X** USB 副屏控制器与双 Agent（Codex / Antigravity）本地 Hook 状态监视器，面向 Windows 10 / 11 x64（`x86_64-pc-windows-msvc`）构建，单文件静态 CRT 免安装运行，标准非管理员权限即可驱动副屏并采集系统监控指标。

---

## 核心特性

- **轻量单文件静态链接**：Release 体积约 **`0.99 MB`**（`1,034,752 B`），[`.cargo/config.toml`](.cargo/config.toml) 默认开启 `+crt-static`，零 `VCRUNTIME140.dll` / UCRT 外置依赖，仅依赖 Windows 系统内置 DLL。
- **低内存与低 CPU 占用**：通过 Win32 `MapViewOfFile(FILE_MAP_READ)` 只读内存映射系统字体（`msyh.ttc` / `msyhbd.ttc` → `simhei.ttf` → `segoeui.ttf` → 内置 `5×7` ASCII 兜底字形）与全局复用渲染缓冲，实测常驻 `Private Working Set` 约 `3.0–4.7 MB`、稳态空闲全逻辑核平均 CPU `< 0.1%`。
- **增量差分刷屏与抢占关屏**：针对 `960×376` RGB565 LE 副屏按 `48×1` 像素块实现差分推送，全帧耗时约 `~1.36 s`、5% 局部更新约 `~186 ms`；支持包间 `preempt_flag` + `end-then-off` 半帧收尾，关屏响应达亚毫秒级（`~0.29 ms`）。
- **双 Agent 状态实时聚合**：通过本机 loopback UDP (`127.0.0.1:47891`) 接收 Codex 与 Antigravity Hook 事件，支持多会话并发隔离、按 `call_id` 配对与墓碑抗乱序、轮次边界区分以及有界队列溢出保护（`SyncDegraded`）。
- **系统托盘与电源事件管理**：无控制台后台驻留与系统托盘菜单（关闭副屏 / 开启副屏、强制全量刷新、退出），并由隐藏顶层 Win32 窗口监听 `WM_POWERBROADCAST` 处理睡眠关屏与唤醒重连。

---

## 硬件与串口协议摘要

| 参数 / 指令 | 规格 |
| :--- | :--- |
| 分辨率与像素格式 | `960 × 376`，RGB565 小端（每帧 `721,920 B`），共 `15,360` 个 `48 × 1` 像素块 |
| USB CDC 设备标识 | `VID = 0x0416`, `PID = 0x90A1`（自动枚举串口或通过 `--port COMx` 指定） |
| 握手与命令包 | `CMD_HANDSHAKE` (`AA 55 AA 55 01 ...`) → 返回 `'A'` (`0x41`)；`CMD_ON` (`0x09`)；`CMD_OFF` (`0x0A`) |
| 图像传输操作码 | 块前缀 `BLOCK_PREFIX = AA 55 AA 55 08 00 00 00` + `[u16 block_idx LE]` + `48 B` payload + `0x00`；帧结束 `FRAME_END = AA 55 AA 55 06 00 00 00` |
| 串口超时配置 | 同步写超时 `150 ms`（逐包 59 B）；全帧截止 `5,000 ms`，差分帧截止 `2,000 ms` |

---

## 快速开始

1. **停用原版控制端**：若原厂 `AOOSTAR-X.exe` 正在运行或已设置开机自启，请先退出并禁用其自启，以免两个程序同时争抢同一 `COM` 端口。
2. **启动后台守护进程**：从 Releases 下载解压后直接双击 `aoostar-screen.exe`，或在 PowerShell 中启动：
   ```powershell
   Start-Process "C:\Path\To\aoostar-screen.exe"
   ```
   程序会自动查找 USB 副屏串口，隐藏控制台并在右下角系统托盘创建图标（右键菜单提供 **关闭副屏 / 开启副屏**、**强制全量刷新**、**退出**）。

### 常用 CLI 命令

```powershell
# 查看版本号
aoostar-screen.exe --version

# 渲染演示界面到 PNG（不连接真机）
aoostar-screen.exe preview --demo --out demo.png

# 渲染演示界面并直接推送到指定串口
aoostar-screen.exe preview --demo --out demo.png --push --port COM3

# 前台调试运行 15 秒并打印统计摘要
aoostar-screen.exe run --keep-console --duration-secs 15

# Hook 契约与状态机自检（无串口环境下也可运行）
aoostar-screen.exe proto-hook-selftest

# 串口发现 / 握手 / 测试图工具
aoostar-screen.exe proto-serial discover
aoostar-screen.exe proto-serial handshake --port COM3
aoostar-screen.exe proto-serial test-pattern --port COM3
```

---

## 配置 Codex 与 Antigravity 全局 Hook

请将示例模板中的 `C:\\Path\\To\\aoostar-screen.exe` 替换为实际存放 `aoostar-screen.exe` 的绝对路径（注意 JSON 字符串内的反斜杠需转义为 `\\`）。

### 1. Codex（`%USERPROFILE%\.codex\hooks.json`）

完整模板见 [examples/codex-hooks.json](examples/codex-hooks.json)。Windows 下 Codex 通过 `pwsh.exe -Command` 执行命令型 Hook，带引号的可执行路径必须前缀 PowerShell 调用运算符 `& `：

```json
{
  "hooks": {
    "SessionStart": [
      {
        "hooks": [
          {
            "type": "command",
            "command": "& \"C:\\Path\\To\\aoostar-screen.exe\" hook --source codex --event SessionStart",
            "timeout": 3
          }
        ]
      }
    ]
  }
}
```

- 覆盖 8 个事件：`SessionStart`、`UserPromptSubmit`、`PreToolUse`、`PostToolUse`、`PermissionRequest`、`Interrupt`、`Stop`、`SessionEnd`。
- 若已有 `~/.codex/hooks.json`，请将各事件数组下的条目追加合并，保留原有其他工具的 Hook。
- 修改配置后首次在 Codex Desktop / 交互界面触发 Hook 时，请按客户端提示允许信任新增的本地命令路径。

### 2. Antigravity（`%USERPROFILE%\.gemini\config\hooks.json`）

完整模板见 [examples/antigravity-hooks.json](examples/antigravity-hooks.json)。Windows 下 Antigravity 通过 `cmd /c` 执行 Hook，路径使用标准双引号包裹即可，覆盖 `SessionStart`、`PreInvocation`、`PostInvocation`、`PreToolUse`、`PostToolUse`、`Stop` 六个事件（`timeout: 3`）。

---

## Agent 状态定义与契约边界

守护进程按优先级聚合同一客户端下所有活跃会话的展示状态：

`SyncDegraded` > `ApprovalRequested` > `RunningTool` > `Thinking` > `StepDone` > `BackgroundBusy` > `Interrupted` > `Error` > `Stale` > `Idle` > `Unknown`

- **Codex**：具备跨事件一致的 `turn_id`，状态机据此过滤旧轮次迟到的 `Stop`；支持识别 `PermissionRequest`（仅在同 `call_id` 或同轮次同名工具执行/结束时精准清除）；`Stop` 不含 `fullyIdle` 字段，有效 `Stop` 直接收敛回 `Idle`（带错误时入 `Error`）。
- **Antigravity**：`invocationNum`、`stepIdx`、`executionNum` 属不同层级计数，无跨事件 `turn_id` 与审批请求通知；`PostInvocation` 后过渡到 `StepDone`，再依据 `Stop` 中的 `fullyIdle` 与 `terminationReason` 区分 `BackgroundBusy`、`Interrupted`、`Error` 或 `Idle`。
- **异常防阻塞**：Hook 客户端限制 `stdin` 读取上限 `64 KB`、超时 `80 ms`，即使守护进程未启动、输入截断或 `stdin` 不关闭，也会在 `<= 120 ms` 内返回合法 JSON 并以退出码 `0` 退出。

---

## 可选脱敏诊断环境变量

仅在排查 Hook 解析或统计耗时时按需设置：

- `AOOSTAR_HOOK_DEBUG=1`：向 `%TEMP%\aoostar-hook-debug.jsonl`（或 `AOOSTAR_HOOK_DEBUG_LOG` 指定文件）写入脱敏 JSONL 摘要（仅含 `session_hash`、`call_id_tail`、`turn_id_hash`、`project_basename`、`tool_input_keys` 等，严禁记录原始 `stdin`、提示词、参数或完整路径）。
- `AOOSTAR_HOOK_TIMING_LOG=<path.csv>`：向指定 CSV 追加 `elapsed_us,status,source,event`。

---

## 模块结构与源码构建

```text
.
├── .cargo/config.toml          # x86_64-pc-windows-msvc 静态 CRT 配置 (+crt-static)
├── Cargo.toml                  # 最小依赖清单与 Release 优化参数
├── examples/
│   ├── antigravity-hooks.json  # Antigravity 全局 Hook 模板
│   └── codex-hooks.json        # Codex 全局 Hook 模板
└── src/
    ├── main.rs                 # CLI 入口与多线程管线编排 (T_UDP / T_SYS / T_QUOTA / T_STATE / T_SER)
    ├── config.rs               # 屏幕尺寸、超时、轮询周期、队列上限与字体回退路径常量
    ├── protocol.rs             # USB CDC 串口枚举、握手、块编码与差分/抢占发送工人
    ├── quota.rs                # Antigravity CLI 与 Codex 本地会话日志 5H/1W 余量采集器
    ├── sys_metrics.rs          # Win32 CPU、内存、本地时间采样与 60s 历史环形缓冲
    ├── renderer.rs             # 960×376 仪表盘渲染、RGB565 转换与 MapViewOfFile 字体加载
    ├── hook_contract.rs        # Codex / Antigravity 输入解析、脱敏摘要与 stdout 策略
    ├── hook_client.rs          # 限时 stdin 读取与 127.0.0.1:47891 UDP 上报客户端
    ├── agent_state.rs          # 并发会话、call_id 墓碑集、轮次过滤与状态聚合机
    ├── power_tray.rs           # 单实例互斥锁、系统托盘图标/菜单与 WM_POWERBROADCAST 处理
    ├── proto_hook_recv.rs      # 有界事件管线 (sync_channel 256) 与 Hook 自检套件
    └── proto_serial.rs         # 串口发现、握手、测试图与基准诊断子命令
```

### 从源码编译与测试

在安装了 Rust（`x86_64-pc-windows-msvc`）、MSVC 工具链与 Windows SDK 的 Windows 环境下执行：

```powershell
cargo build --release
cargo test
```

编译产物位于 `target\release\aoostar-screen.exe`。
