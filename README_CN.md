# GEHi — Google Earth & Esri Wayback 历史影像引擎 (v1.1)

[![CI](https://github.com/P-Coke/GEHi/actions/workflows/ci.yml/badge.svg)](https://github.com/P-Coke/GEHi/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/P-Coke/GEHi)](https://github.com/P-Coke/GEHi/releases)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Python](https://img.shields.io/badge/python-3.9%2B%20(abi3)-blue)](pyproject.toml)
[![Rust](https://img.shields.io/badge/rust-1.88%2B-orange)](Cargo.toml)

**[English](README.md) | 简体中文**

**GEHi** 是一个面向遥感工程、科研批处理与 AI Agent 的高性能 **Google Earth & Esri World Imagery Wayback 历史影像** 核心引擎、命令行工具（CLI）与 Python SDK，基于 Rust（Tokio + BoringSSL + Pure-Rust GeoTIFF / GPKG / MBTiles）和 PyO3（`abi3-py39`）构建。

支持多要素“**查片 → 挑片 → 下片**”结构化流水线、多格式矢量自动重投影、双数据源（Google Earth + Esri Wayback）检索与下载、百级小多边形多时相全局展平批量调度、多代理出口自适应高并发、无损 GeoPackage/MBTiles 打包、纯 Rust 金字塔/COG 输出与确定性断点续传。

---

## 核心工程特性（v1.1）

1. **结构化“查片 → 挑片 → 下片”流水线（`catalog` + 声明式选片）**
   - `gehi catalog` 对全部矢量要素执行**单次联合 BFS `qp-*` 四叉树包聚合**，同时输出可人工勾选（`select` 列 `0`/`1`）的长表 `catalog.csv` 与 `Year × Feature` 覆盖率矩阵 CSV。
   - 支持 `--provider-include` / `--provider-exclude` 影像供应商正则/子串过滤，以及声明式 `SelectionRule` JSON（`--spec`：`yearly` / `date_window` / `exact_dates` / `latest_n`）与双源优先/补齐选片直接编译为批量下载任务。
2. **多格式矢量输入与 STAC 1.0.0 云原生元数据导出**
   - `--aoi` 原生支持 `.geojson`、`.shp`、`.gpkg`、`.kml`、`.kmz`、`.wkt`，非 `EPSG:4326` 矢量自动重投影至 WGS84，支持 `--id-field <COL>` 按属性拆分多要素 `feature_id`。
   - 内置纯 Rust **STAC 1.0.0** Item / Collection 导出器（CLI `--stac` / `--out-stac <DIR>`、Python `stac_json` / `gehi.export_stac`），自带 `proj:*` v1.1.0 扩展与相对资产路径。
   - Python SDK 提供 `gehi.read_features(path, id_field=None)`、`gehi.features_from_geodataframe(gdf, id_field=None)` 与 `gehi.export_stac(...)`。
3. **双历史影像数据源全链路对齐（Google Earth + Esri Wayback）**
   - 通过 `--source google|wayback|all` 在 `dates`、`catalog`、`plan` 中检索 Google Earth（Keyhole `EPSG:4326`，zoom `0..=30`）、Esri World Imagery Wayback（原生 Web Mercator `EPSG:3857`，zoom `0..=23`；采用**并行 Wayback Skip-Chain 探测**大幅加速时相发现）或联合视图（`all`）。
   - Wayback 已全面对齐 `jpeg-passthrough` 零重编码、`--crs`/`--preview-png`/`--provenance`/`.tfw`、`plan`、`read_array`、`dump` 以及跨任务瓦片去重并发批处理。
4. **全局展平批量调度器、多代理池与断点续传（`gehi batch`）**
   - 面向 100+ 小多边形 × 多时相任务，采用**连续滑动窗口 + 最大重叠贪心准入（Continuous Sliding Window GeoTIFF Batch）**调度（`--max-active-tasks 16`、`--max-ram-mb 512`），消除波次尾部等待并进行跨任务全局瓦片去重拉取。
   - 支持 `--proxy`、`GEHI_PROXIES` 与 `--proxy-file`（`.txt` / `.json` / `.toml`）多代理出口池，可选 `--include-direct` 混用直连出口或 `--no-proxy` 强制直连；每个出口运行独立 HTTP/2 连接池（默认 `connections=8`，上限 `16`）、**BBR 跨会话热启动**（稳态窗口与最小 RTT 持久化于 `meta.sqlite`，1 小时内下次启动直接按 `0.6 × steady_window` 热启）与 **Goodput-RTT 联合路由**（默认 `min=16, initial=48, max=512`）。
   - `--job-dir <DIR>` 持久化写出 `job_state.jsonl`、`failed_tasks.jsonl`、`failed_tasks.csv`，支持 `--resume <DIR>` 与 `--retry-only-retryable` 精准断点续传。
5. **无损多时相打包与纯 Rust 金字塔 / COG**
   - 支持 `--pack tif|gpkg|mbtiles`：`gpkg`（GeoPackage）与 `mbtiles`（MBTiles 1.3）直接封装原始校验 JPEG 瓦片，实现多时相零重编码无损归档。
   - GeoTIFF 默认采用 `--compression jpeg-passthrough`（零解码/零重编码原始 Keyhole JPEG 直通，输出范围向外吸附至 256px 瓦片边界）；当启用 `--alpha`/`--clip-aoi`/`--crs`/`--fallback-levels`/`--preview-png`/`--overviews`/`--cog` 等像素修改选项或触发父级回退时**自动无感降级为精确 bbox 像素对齐的 `deflate`**（若下游需要严格贴合 bbox 尺寸，可显式指定 `--compression deflate`）。同时支持 `deflate`/`zstd`/`lzw`/`jpeg`/`none`、`--overviews`（纯 Rust 分块多级金字塔）、`--cog`（优先调用 `gdal_translate -of COG`，无 GDAL 时自动降级为纯 Rust 分块金字塔）、Auto BigTIFF、`--provenance`、`--world-file` 与内存护栏 `--max-raster-mb`（默认 `512`）。
6. **L1/L2/L3 三级缓存（默认 `--cache meta`）与 Agent-Native JSON CLI**
   - 默认 `--cache meta` 仅持久化 `meta.sqlite`（`dbRoot.v5` + `qp-*` 包 + BBR 跨会话热启动状态），**绝不创建 `tiles.sqlite`**；仅在显式指定 `--cache full` 时启用 L3 瓦片持久化。
   - CLI 默认在 **stdout** 输出单行 JSON 信封（`schema_version: "1"`），进度与日志严格输出至 **stderr**，配合确定性退出码（`0/2/3/4/5/6/7/130`）与瓦片预算护栏（`--max-tiles 5000`）。

---

## 架构总览（Workspace Layout）

```text
GEHi/
├── Cargo.toml                  # Rust Workspace（v1.1.0, edition 2024, rust-version 1.88）
├── pyproject.toml              # maturin 构建配置（gehi._gehi, abi3-py39）
├── crates/
│   ├── gehi-core/              # 核心 Rust 引擎库
│   │   └── src/
│   │       ├── proto/          # dbRoot.v5 解密与 Keyhole qp-* 协议解析
│   │       ├── provider/       # Esri World Imagery Wayback 原生 EPSG:3857 适配器
│   │       ├── vector/         # 多格式矢量读取（GeoJSON/SHP/GPKG/KML/KMZ/WKT）与 WGS84 重投影
│   │       ├── tile.rs         # Keyhole 四叉树坐标、PackedDate、BBox/AOI 解析
│   │       ├── bfs.rs          # 4 层 BFS qp-* 包聚合与祖先回退解析器
│   │       ├── egress/         # wreq BoringSSL HTTP/2 多出口池、AIMD、域名白名单与凭据脱敏
│   │       ├── cache/          # L1 moka Single-Flight + L2/L3 单写者 WAL SQLite
│   │       ├── raster/         # zune-jpeg 解码、纯 Rust 流式 GeoTIFF、XYZ 渲染与 gdalwarp
│   │       ├── export/         # 无损 GeoPackage / MBTiles 打包与纯 Rust 金字塔 / COG
│   │       ├── engine/         # 统一异步引擎（catalog/query/resolve/download/batch/dump/preview）
│   │       └── error.rs        # GEHI_* 结构化错误码与退出码映射
│   ├── gehi-cli/               # `gehi` 命令行二进制（Agent JSON 信封 + 文本模式）
│   └── gehi-py/                # PyO3 绑定层（暴露高/中/低三级 Python API）
├── .claude-plugin/             # Claude Code 插件与市场清单（marketplace.json / plugin.json）
├── python/
│   ├── gehi/                   # Python 包入口（__init__.py, _gehi.pyi, py.typed）
│   └── tests/                  # pytest 与 Skill 契约测试
└── skills/
    └── gehi/                   # 严格渐进式披露 AI Agent Skill（agentskills.io 规范）
        ├── SKILL.md            # 极简路由入口（≤ 55 行 / ≤ 1.8 KB）
        ├── scripts/            # 零依赖纯标准库脚本（ensure_gehi.py, summarize_catalog.py）
        ├── assets/             # 经 Schema 校验的配置与选片规则模板
        ├── references/         # 按需加载文档（workflow / recipes / python-api / troubleshooting）
        └── evals/              # 正负向触发与工作流评测集
```

---

## 编译与安装（Installation）

### 方式一：AI Agent 一句话安装 Skill（推荐）

在 Claude Code / Codex / Cursor / Antigravity / OpenCode 等任意 Agent 中直接输入：

> 「帮我安装这个 skill `https://github.com/P-Coke/GEHi`」

**Agent 可执行安装协议**：
1. **安装 Skill 目录**（`skills/gehi/`）：
   - 通用标准（推荐，覆盖 40+ Agent）：`npx skills add P-Coke/GEHi -g`
   - Claude Code 原生插件：`/plugin marketplace add P-Coke/GEHi` → `/plugin install gehi@gehi`
   - 无 Node 兜底：使用 `git clone --depth 1 --filter=blob:none --sparse https://github.com/P-Coke/GEHi.git` 拉取 `skills/gehi/` 并拷贝到对应目录（`.agents/skills/gehi`、`~/.claude/skills/gehi`、`~/.codex/skills/gehi`、`~/.cursor/skills/gehi`、`~/.gemini/config/skills/gehi`）。
2. **自举 `gehi` 单文件 CLI（默认不碰任何 Python 环境，含 SHA-256 校验）**：
   ```bash
   python <skill_dir>/scripts/ensure_gehi.py --install cli
   ```
   *（仅在任务需要 NumPy/GeoPandas/自定义 Python 脚本时，才在项目虚拟环境按需执行 `pip install gehi`。）*

### 方式二：PyPI 预编译 Wheel & GitHub Releases 二进制

```bash
# 直接从 PyPI 安装 Python SDK（abi3-py39，支持 Python 3.9–3.13+）
pip install gehi
```

单文件 CLI 二进制（Windows / Linux x86_64 & ARM64 / macOS）可在 [GitHub Releases](https://github.com/P-Coke/GEHi/releases) 直接下载。

### 方式三：从源码编译（Build from Source）

#### 前置依赖

- **Rust 工具链**：Rust ≥ `1.88`（Edition 2024）。
- **BoringSSL 编译工具链**（`wreq` 依赖 `boring2` 从源码编译 BoringSSL）：
  - **Windows (MSVC)**：Visual Studio Build Tools（C++ 桌面开发）、`cmake`、`nasm`、`perl`（如 Strawberry Perl）以及 `clang`/`libclang`（LLVM）。
  - **Linux**：`build-essential`、`cmake`、`clang`、`libclang-dev`、`perl`（可选 `ninja-build`）。
  - **macOS**：Xcode Command Line Tools、`cmake`、`ninja`。
- **Python 构建（如需 Python SDK）**：Python ≥ `3.9`、`maturin>=1.7,<2.0`、`numpy>=1.24`。
- **可选运行时依赖**：`gdalwarp`（仅 `--crs` 非原生投影重投影需要）、`gdal_translate`（`--cog` 优先使用，缺失时自动降级为纯 Rust 分块金字塔）。可通过 `gehi doctor` 检查。

### 1. 编译 CLI 二进制

```bash
cargo build --release -p gehi-cli
# Windows: target/release/gehi.exe
# Linux/macOS: target/release/gehi
```

### 2. 构建并安装 Python Wheel（`abi3-py39`）

```bash
maturin build --release
pip install target/wheels/gehi-*.whl
# 或在当前虚拟环境中开发安装：
maturin develop --release
```

### 3. 运行测试

```bash
cargo test
pytest python/tests
```

---

## CLI 快速上手与完整参考

### 工作流 A：单区域 4 步标准闭环

```bash
# 1. 诊断连通性、dbRoot.v5 延迟、代理池、缓存状态与 GDAL
gehi doctor

# 2. 发现目标区域的历史影像日期与覆盖率（支持 --source google|wayback|all）
gehi dates --bbox 116.385,39.900,116.400,39.915 -z 17 --source all \
  --from 2015-01-01 --to 2024-12-31 --min-coverage 0.8

# 3. 零瓦片 HTTP 请求的 Dry-Run 预算与时相保真度规划
gehi plan --bbox 116.385,39.900,116.400,39.915 -z 17 --date 2020-05-01 --match on_or_before --fallback-levels 1

# 4. 下载带金字塔的 GeoTIFF，同时生成科学溯源 JSON 与预览 PNG
gehi download \
  --bbox 116.385,39.900,116.400,39.915 \
  -z 17 --source google --date 2020-05-01 --match on_or_before --fallback-levels 1 \
  --compression deflate --overviews --provenance --preview-png ./out/preview.png \
  -o ./out/beijing_2020_z17.tif
```

### 工作流 B：百级多边形“查片 → 挑片 → 下片”

```bash
# 1. 查片：读取多格式矢量（SHP/GPKG/KML/KMZ/GeoJSON/WKT），一次联合 BFS 导出选片表与年份覆盖矩阵
gehi catalog --aoi ./plots.gpkg --id-field plot_id -z 17 \
  --source all --from 2018-01-01 --to 2025-12-31 --min-coverage 0.85 \
  --provider-include "Maxar|Airbus" --provider-exclude "Landsat" \
  --out-csv ./catalog.csv --out-matrix ./coverage_matrix.csv

# 2a. 挑片（人工）：在 Excel/pandas 中将 catalog.csv 的 select 列改为 1，然后批量无损打包为 GeoPackage
gehi --proxy-file ./proxies.toml batch \
  --manifest ./catalog.csv --aoi ./plots.gpkg --id-field plot_id \
  --source google --pack gpkg --out-dir ./out/gpkg/ --job-dir ./job_ledger/

# 2b. 挑片（声明式规则 --spec）：按 SelectionRule JSON 自动筛选并导出 COG
gehi batch --aoi ./plots.gpkg --id-field plot_id --spec ./rules.json -z 17 \
  --source google --cog --out-dir ./out/cogs/ --job-dir ./job_ledger/

# 3. 断点续传：仅重试上次可重试的失败任务
gehi batch --manifest ./catalog.csv --aoi ./plots.gpkg --id-field plot_id \
  --out-dir ./out/gpkg/ --resume ./job_ledger/ --retry-only-retryable
```

> **提示**：坐标严格遵循 **经度在前、纬度在后**（`lon,lat` 与 `west,south,east,north`，单位 `EPSG:4326` 度）；日期严格使用 ISO 格式 `YYYY-MM-DD` 或 `latest`。

### 全局参数（可置于子命令前或后）

| 参数 | 环境变量 | 默认值 | 说明 |
| :--- | :--- | :--- | :--- |
| `--proxy <URL>` | `GEHI_PROXIES` | 系统代理 | HTTP/HTTPS/SOCKS5 代理，可重复传入或逗号分隔以启用多出口池 |
| `--proxy-file <FILE>` | — | — | 多代理池配置文件，支持 `.txt`（每行一条）、`.json`、`.toml` |
| `--include-direct` | — | `false` | 在配置的代理池前额外加入一个直连出口 |
| `--no-proxy` | — | `false` | 显式直连模式，忽略系统代理、`--proxy` 与 `--proxy-file` |
| `--cache <meta\|full\|off>` | — | `meta` | 缓存模式：`meta`（仅 L1 + `meta.sqlite`，零 `tiles.sqlite`）、`full`（+ `tiles.sqlite`）、`off`（纯内存 L1） |
| `--cache-dir <DIR>` | `GEHI_CACHE_DIR` | 平台缓存目录 | 持久化 SQLite 缓存目录（如 `%LOCALAPPDATA%/gehi/cache`） |
| `--max-cache-gb <F64>` | `GEHI_MAX_CACHE_GB` | `10.0` | `full` 模式下 `tiles.sqlite` 上限（GiB） |
| `--connections <1..=16>` | — | `8` | 每个出口的持久 HTTP/2 连接数 |
| `--min-concurrency <N>` / `--max-concurrency <N>` | — | `16` / `512` | 单出口 AIMD 并发窗口下限与上限（初始值 `48`） |
| `--timeout-secs <SECS>` | — | `30` | 单次 HTTP 请求超时（秒） |
| `--format <json\|text>` / `--json` | — | `json` | stdout 输出格式；`--json` 为强制 JSON 信封的简写 |
| `--progress <none\|jsonl\|bar>` | — | TTY=`bar`, 非TTY=`none` | stderr 进度输出；非 TTY 下 `bar` 自动降级为低频 `jsonl` |

**多代理配置文件示例（`--proxy-file`）**：

```toml
# proxies.toml（亦支持纯文本每行一个 URL 或 JSON 数组/对象）
include_direct = false

[[egresses]]
name = "egress-1"
proxy_url = "http://127.0.0.1:10808"
connections = 8
max_concurrency = 256

[[egresses]]
name = "egress-2"
proxy_url = "http://127.0.0.1:10809"
connections = 8
max_concurrency = 256
```

### 8 个子命令详解

| 子命令 | 用途 | 关键参数 |
| :--- | :--- | :--- |
| `gehi doctor` | 探测连通性、`dbRoot.v5` 版本与 RTT、多代理出口指标、缓存及 `gdalwarp` | 使用全局参数（如 `--proxy` / `--proxy-file` / `--no-proxy`） |
| `gehi dates` | 查询点或 AOI 的可用历史影像日期与覆盖率 | `--point <lon,lat>` 或 `--bbox`/`--aoi`/`--wkt` + `--id-field`；`-z`（AOI 必填）或 `--min-zoom`/`--max-zoom`（点默认 `14..=19`）；`--source <google\|wayback\|all>`、`--from`/`--to`、`--min-coverage`、`--fallback-levels`、`--out-geojson` |
| `gehi catalog` | 多要素联合 BFS 查片并导出选片 CSV 与年份覆盖矩阵 | `--bbox`/`--aoi`/`--wkt` + `--id-field`、`-z`（默认 `16`）、`--source <google\|wayback\|all>`、`--from`/`--to`、`--min-coverage`、`--provider-include`/`--provider-exclude`、`--fallback-levels`、`--max-tiles`（默认 `5000`）、`--out-csv`、`--out-matrix` |
| `gehi plan` | Dry-Run 下载计划（**零瓦片 HTTP 请求**），预估尺寸、字节数与时相保真度 | `--bbox`/`--aoi`/`--wkt`、`-z`、`--source <google\|wayback\|all>`、`--date`（默认 `latest`）、`--match`（`exact`/`on_or_before`/`closest`/`on_or_after`）、`--max-date-diff-days`、`--fallback-levels`、`--max-tiles` |
| `gehi download` | 下载单/多时相 GeoTIFF（可选金字塔/COG）或无损 GPKG/MBTiles | 同 `plan`（`--source google\|wayback`）+ `-o <PATH>`、`--pack <tif\|gpkg\|mbtiles>`、`--overviews`、`--cog`、`--max-raster-mb`（默认 `512`）、`--compression <jpeg-passthrough\|deflate\|zstd\|lzw\|jpeg\|none>`（默认 `jpeg-passthrough`，有像素修改选项时自动降级为 `deflate`）、`--jpeg-quality`（`90`）、`--alpha`/`--no-alpha`、`--clip-aoi`、`--crs`、`--preview-png`、`--preview-max-edge`、`--provenance`、`--world-file`、`--resample`、`--bigtiff`、`--overwrite` |
| `gehi batch` | 全局展平批量调度（支持 JSONL、`catalog.csv` 或 `--spec` 声明式规则） | `--tasks`/`--manifest <FILE>` 或 `--aoi <FILE> --spec <RULES.JSON>`、`--id-field`、`-z`、`--out-dir`/`-o`、`--source <google\|wayback>`、`--pack <tif\|gpkg\|mbtiles>`、`--overviews`、`--cog`、`--job-dir`、`--resume`、`--retry-only-retryable`、`--max-active-tasks`（`16`）、`--max-ram-mb`（`512`）、`--max-raster-mb`、`--max-tiles`（`5000`）、`--overwrite` |
| `gehi dump` | 导出经 JPEG 校验的原始 Keyhole 瓦片与 `manifest.json`（不拼接） | 同 `plan` + `-o <DIR>`、`--format-template`（默认 `{z}/{col}/{row}.jpg`，支持 `{z},{col},{row},{path},{date},{epoch},{provider}`）、`--no-manifest` |
| `gehi cache` | 管理本地缓存：`stats`、`prune --max-gb <F64>`、`clear --scope <all\|meta\|tiles\|dbroot\|packets\|negative>` | `gehi cache stats` 在 `meta` 模式下绝不创建 `tiles.sqlite` |

**声明式选片规则示例（`rules.json`，供 `gehi batch --spec` 使用）**：

```json
[
  {
    "feature_id": null,
    "rule": {
      "kind": "yearly",
      "from_year": 2018,
      "to_year": 2024,
      "season_from": [6, 1],
      "season_to": [9, 30],
      "pick": "best_coverage",
      "min_coverage": 0.9
    }
  }
]
```

### JSON 输出信封与确定性退出码

默认 `--format json` 在 **stdout** 输出固定结构信封：

```json
{
  "ok": true,
  "schema_version": "1",
  "command": "plan",
  "data": { "...": "..." },
  "warnings": [],
  "error": null,
  "telemetry": { "elapsed_ms": 412, "engine": { "...": "..." } }
}
```

| 退出码 | 错误码 (`error.code`) | 可重试 | 典型原因与处置 |
| :--- | :--- | :--- | :--- |
| `0` | — | — | 成功（仍应检查 `warnings[]`、`missing_tiles` 与 `exact_date_ratio`） |
| `2` | `GEHI_INVALID_INPUT` | 否 | 经纬度顺序错误、非法日期/层级（Google `>30`/Wayback `>23`）、对 `download`/`batch` 传入 `--source all` 或参数冲突 |
| `3` | `GEHI_NO_DATA` | 否 | 目标日期/层级无影像；用 `gehi dates`/`catalog` 查询或放宽 `--match` / `--fallback-levels` |
| `4` | `GEHI_BUDGET_EXCEEDED` | 否 | 超出 `--max-tiles`（默认 `5000`）或 `--max-raster-mb`（默认 `512`）护栏；参考 `error.details.recommended_zoom` |
| `5` | `GEHI_RATE_LIMITED` | 是 | 上游限流（429/403/503）；运行 `gehi doctor`，降低 `--max-concurrency` 或增加 `--proxy`/`--proxy-file` |
| `5` | `GEHI_NETWORK` | 是 | DNS/TLS/代理/超时故障；运行 `gehi doctor` 检查代理与连通性 |
| `6` | `GEHI_PROTOCOL` | 否 | `dbRoot.v5` 或 `qp-*` 协议载荷异常；运行 `gehi doctor` 并清理 `meta` 缓存 |
| `7` | `GEHI_IO` | 否 | 输出文件已存在且未传 `--overwrite`，或路径/权限/磁盘错误 |
| `130` | `GEHI_CANCELLED` | 否* | 收到 `Ctrl+C` 中断（缓存与批处理账本已安全刷新，可直接重跑或 `--resume` 续传） |

---

## Python SDK 快速上手

`gehi` 提供面向不同抽象层级的 **三层 Python API**，并自带完整类型存根（`python/gehi/_gehi.pyi`）与细粒度异常体系（`GehiError` 及 `InvalidInputError`、`NoDataError`、`BudgetExceededError`、`RateLimitedError`、`NetworkError`、`ProtocolError`、`IoError`、`CancelledError`）。

> **统一默认值**：CLI 与 Python SDK 已统一核心默认值：`cache_mode="meta"`、`compression="jpeg_passthrough"`（CLI `--compression jpeg-passthrough`，像素修改选项激活时自动降级为 `deflate`）、`connections=8`、`min_concurrency=16`、`initial_concurrency=48`、`max_concurrency=512`、`max_raster_mb=512`、`default_max_tiles=5000`、`alpha=False`、`fallback_levels=0`。

### Tier 1 — 高层业务 API（多格式矢量、查片/选片、GeoTIFF/COG/GPKG 与批量调度）

```python
import gehi

# 读取多格式矢量（.geojson/.shp/.gpkg/.kml/.kmz/.wkt，自动转 EPSG:4326）
# 若已有 GeoPandas GeoDataFrame，可直接调用 gehi.features_from_geodataframe(gdf, id_field="plot_id")
features = gehi.read_features("plots.gpkg", id_field="plot_id")

with gehi.Client(cache_mode="meta", proxy_file="proxies.toml") as client:
    # 1. 健康检查
    diag = client.doctor()

    # 2. 多要素联合 BFS 查片 + 导出选片 CSV 与年份覆盖矩阵
    catalog = client.query_catalog(
        features,
        zoom=17,
        source="all",
        date_from="2018-01-01",
        min_coverage=0.85,
        provider_include=["Maxar", "Airbus"],
        out_csv="catalog.csv",
        out_matrix="coverage_matrix.csv",
    )

    # 3. 声明式选片（或用 compile_from_catalog_csv 读取人工勾选后的 catalog.csv）
    tasks = client.compile_selection(
        catalog,
        rules=[{"kind": "yearly", "from_year": 2019, "to_year": 2024, "pick": "best_coverage"}],
        out_dir="out/gpkg",
        features=features,
    )

    # 4. 全局展平批量下载 + 无损 GeoPackage 打包 + 断点续传账本
    batch_results = client.download_batch(
        tasks,
        job_dir="job_ledger",
        pack="gpkg",
        max_active_tasks=16,
        max_ram_mb=512,
    )

    # 5. 单区域下载（支持 source="google"|"wayback", pack="tif"|"gpkg"|"mbtiles", overviews/cog）
    report = client.download_geotiff(
        aoi=(116.385, 39.900, 116.400, 39.915),
        zoom=17,
        date="2020-05-01",
        out_path="out/beijing_2020_z17.tif",
        source="google",
        overviews=True,
        provenance_json=True,
        preview_png="out/beijing_2020_preview.png",
        overwrite=True,
    )
```

### Tier 2 — 中层数据流 API（瓦片解析、内存数组、XYZ 瓦片服务）

```python
import gehi

bbox = (116.385, 39.900, 116.400, 39.915)

with gehi.Client() as client:
    plans = client.resolve_tiles(bbox, zoom=17, date="2020-05-01", fallback_levels=1)
    fetched = client.fetch_tiles(plans, decode=True)  # 每项含 jpeg / array / date / from_cache

    # 直接读取拼接后的内存影像数组 (H, W, C) uint8 与地理元数据（无需写盘）
    arr, meta = client.read_array(bbox, zoom=17, date="2020-05-01", alpha=True)
    print(arr.shape, meta["crs"], meta["geotransform"], meta["actual_dates"])

    # 动态渲染 Web Mercator XYZ (z/x/y) 256x256 RGBA 瓦片及 PNG 字节
    rgba, png_bytes, xyz_meta = client.render_xyz_tile(date="2020-05-01", z=16, x=53958, y=24844)
```

*(Tier 2 同时提供 `dump_tiles()`、`dbroot_info()` 与 `provider_copyright(provider_id)`。)*

### Tier 3 — 底层协议、遥测与离线几何数学

```python
import gehi

# 纯离线 Keyhole 坐标与四叉树数学（无需初始化 Client，无网络 IO）
tile = gehi.lonlat_to_tile(116.391, 39.907, level=17)
same = gehi.tile_from_path(tile["path"])
same2 = gehi.tile_from_row_col(tile["row"], tile["col"], tile["level"])
tiles = gehi.aoi_to_tiles((116.385, 39.900, 116.400, 39.915), zoom=17)
prefixes = gehi.tiles_to_packet_prefixes(tiles)

# 底层协议包、原始瓦片拉取、引擎遥测与缓存维护
with gehi.Client() as client:
    info = client.dbroot_info()
    pkt = client.get_packet(prefix="", epoch=info["quadtree_version"])
    print(client.metrics())
    print(client.cache_stats())
    client.flush()
```

---

## AI Agent Skill 集成指南

仓库自带符合 **`agentskills.io` 开放规范**、严格 **四层渐进式披露** 的 AI Agent Skill（[skills/gehi/](skills/gehi/)），同时配套 `.claude-plugin/` 清单以支持 Claude Code 插件市场一键安装。

- **L0 路由层**：`SKILL.md` YAML frontmatter（精准中英触发词 + 负向排除 Sentinel-2/Landsat/DEM/OSM）。
- **L1 入口层**：`SKILL.md` 正文严控在 **≤ 55 行 / ≤ 1.8 KB**（仅含 Preflight、6 行意图路由表与 5 条硬护栏，CI 强制门禁防膨胀）。
- **L2 按需层**：`references/{workflow,recipes,python-api,troubleshooting}.md` 与 `assets/` 模板，按需读取前 0 token 占用。
- **L3 脚本层**：`scripts/ensure_gehi.py`（零依赖环境自检 + CLI 二进制 SHA-256 校验安装）与 `scripts/summarize_catalog.py`（大体积 JSON/CSV 高密度摘要器），直接执行不占上下文。

### 安装方式

- **通用一键安装（推荐）**：`npx skills add P-Coke/GEHi -g` 后执行 `python <skill_dir>/scripts/ensure_gehi.py --install cli`
- **Claude Code 原生插件**：`/plugin marketplace add P-Coke/GEHi` → `/plugin install gehi@gehi`
- **手工挂载**：将整个 `skills/gehi/` 复制到 `.agents/skills/gehi/`、`~/.claude/skills/gehi/`、`~/.codex/skills/gehi/`、`~/.cursor/skills/gehi/` 或 `~/.gemini/config/skills/gehi/`。

---

## 致谢与免责声明（Credits & Disclaimer）

- **致谢**：感谢 [GEHistoricalImagery](https://github.com/Mbucari/GEHistoricalImagery) 等开源社区项目在 Google Earth Keyhole 历史影像协议研究上的先驱工作。
- **免责声明**：本项目仅面向学术研究、教育与合规遥感分析用途。所有历史影像数据的知识产权与使用条款均归 Google、Maxar、Airbus、CNES、Esri 等原始影像提供商所有；使用本工具时请遵守当地法律法规及相关服务条款，合理控制并发频率。
- **许可证**：本项目基于 [MIT License](LICENSE) 开源。
