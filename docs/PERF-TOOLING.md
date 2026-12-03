# WBOX 性能检测工具链

WBOX 的性能方法论是「先测量，再优化」。四层工具各回答一个问题：

| 工具 | 回答的问题 | 位置 |
|---|---|---|
| `design/perf-bench.py` | 首帧 / 每帧重绘快不快 | design/ |
| `design/perf-probe.py` | 空闲 / 动画 / 浮层的 CPU 成本 | design/ |
| `test/perf_mem_probe.py` | 长窗口内存 / 句柄 / GDI 是否泄漏 | test/ |
| **`design/profile-cpu.py`** | **慢在哪一行（CPU 热点定位）** | design/ |

前三者测「快不快」，最后这个补上「慢在哪一行」。

## 前置条件

- `tools/py-spy.exe`（py-spy 0.4.4，随仓库提供，不进 PyInstaller 打包产物）。
- **管理员终端**运行：py-spy 读取其他进程内存需要 `SeDebugPrivilege`。
- 被采样的 `python38.dll` **不能是 UPX 压缩的**。`src/abg.spec` 已将
  `python38.dll` 加入 `upx_exclude`，新构建的产品可直接采样；旧构建物
  （v2.19.2 之前）会报 `Failed to find .data section in PE binary`，需重建。

## 用法

```
:: 实时热点视图（守护进程，15 秒；需在交互式终端运行）
C:\Python38\python.exe design\profile-cpu.py top -d 15 -r 100

:: 生成火焰图，采样 30 秒
C:\Python38\python.exe design\profile-cpu.py flame -d 30 -r 100 -o design\cpu-flame.svg

:: 采设置面板而非守护
C:\Python38\python.exe design\profile-cpu.py flame --panel -d 20
```

参数：
- `top` / `flame`：实时视图 / 火焰图 SVG。
- `-d, --duration`：采样秒数（默认 15）。
- `-r, --rate`：采样频率 Hz（默认 100）。
- `--guard` / `--panel` / 默认自动（优先守护）。
- `-o, --output`：火焰图输出路径（默认 `design/cpu-flame.svg`）。

## 怎么读火焰图

浏览器打开 SVG，横轴是 CPU 时间占比，不是时间顺序。找**最宽的顶部平台**——
那就是占用 CPU 最多的 Python 函数调用栈。自底向上读调用链，自顶向下找热点帧。
`top` 视图则直接按自我耗时排序，适合快速确认哪个函数最热。

采样期间要主动复现卡顿场景（打开面板、切皮肤、游戏启动等），否则采到的
主要是空闲栈，没有诊断价值。

## 性能预算（对照基线）

来自 `docs/SKIN-SPEC.md` 与 README 的对拍记录，改动 UI 后应复测：

| 指标 | 预算 / 基线 |
|---|---|
| 面板首帧 | ≤ 180 ms（v2.13.0 实测 296 ms，v2.17.0 优化目标 180 ms） |
| 空闲 CPU | 0.0 % |
| 面板私有内存增量 | ≤ 32 MB |
| 图标光栅化 | 108 → 29 ms（占首帧约 1/3） |

## 为何排除 python38.dll 的 UPX 压缩

py-spy 采样 CPython 进程时，要先在 `python38.dll` 的 PE 结构里定位解释器
状态符号。UPX 压缩会重命名 PE 段（`.data` → UPX 段），py-spy 因此报
`Failed to find .data section in PE binary`。排除该 DLL 的压缩即恢复可采样性，
代价是分发体积增加约 2.8 MB（1.4 MB → 4.2 MB），不影响运行时行为。
