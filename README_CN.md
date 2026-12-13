# GEHi

[![CI](https://github.com/P-Coke/GEHi/actions/workflows/ci.yml/badge.svg)](https://github.com/P-Coke/GEHi/actions/workflows/ci.yml)
[![PyPI](https://img.shields.io/pypi/v/gehi)](https://pypi.org/project/gehi/)
[![Release](https://img.shields.io/github/v/release/P-Coke/GEHi)](https://github.com/P-Coke/GEHi/releases)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Python](https://img.shields.io/badge/python-3.9%2B%20(abi3)-blue)](pyproject.toml)

**[English](README.md) | 简体中文**

高性能 Rust 引擎、Agent-Native JSON CLI 与 `abi3-py39` Python SDK，用于检索与下载 **Google Earth 历史影像**（`EPSG:4326`）与 **Esri World Imagery Wayback**（`EPSG:3857`）。

## 核心亮点

- **高速低占用**：BoringSSL HTTP/2 多出口代理池 + BBR 跨会话热启动；默认零重编码 **`jpeg-passthrough`** GeoTIFF（启用像素修改时自动降级 `deflate`）；纯 Rust 流式分块金字塔/COG；默认仅持久化元数据缓存（`--cache meta`）。
- **双源全链路对齐**：`dates`、`catalog`、`plan`、`download`、`read_array`、`dump` 与混源 `batch` 统一支持 `--source google|wayback|all`。
- **查片 → 挑片 → 下片**：原生多格式矢量（`.geojson`/`.shp`/`.gpkg`/`.kml`/`.kmz`/`.wkt`）自动转 WGS84，导出 `catalog.csv` 与覆盖矩阵，支持 `--spec` 声明式规则、滑动窗口批调度与毫秒级 `--resume`。
- **云原生与 GIS 交付**：无损多时相 `--pack gpkg|mbtiles`、`--cog`/`--overviews`、内置 **STAC 1.0.0** 导出（`--stac` / `--out-stac` / `gehi.export_stac`），以及面向 QGIS/桌面 GIS 实时交互浏览的本地 **`gehi serve`** XYZ/WMTS（512px 96 DPI）瓦片与控制面服务。
- **Agent 原生设计**：stdout 单行 JSON 信封、确定性退出码（`0/2/3/4/5/6/7/130`）、`--max-tiles 5000` 护栏及超轻量渐进式 Agent Skill。

## 安装

**Python SDK（PyPI）**——支持 Python 3.9–3.13+（Windows / Linux x86_64 & ARM64 / macOS）：
```bash
pip install gehi
```

**单文件 CLI 二进制**——前往 [GitHub Releases](https://github.com/P-Coke/GEHi/releases) 直接下载 `gehi` / `gehi.exe`。

**AI Agent Skill（一句话安装）**——在任意 Agent 直接输入「帮我安装这个 skill `https://github.com/P-Coke/GEHi`」，或执行：
```bash
npx skills add P-Coke/GEHi -g
python <installed-skill-dir>/scripts/ensure_gehi.py --install cli
```
*（Claude Code 原生插件：`/plugin marketplace add P-Coke/GEHi` → `/plugin install gehi@gehi`；无 Node 兜底与各客户端路径见 [docs/agent-skill.md](docs/agent-skill.md)。）*

## 快速开始

```bash
# 1. 检查连通性、代理池、缓存与可选 GDAL
gehi doctor

# 2. 联合查询 Google Earth 与 Esri Wayback 历史日期
gehi dates --bbox 116.385,39.900,116.400,39.915 -z 17 --source all --from 2018-01-01

# 3. 下载零重编码 GeoTIFF 并附带 STAC 1.0.0 元数据
gehi download --bbox 116.385,39.900,116.400,39.915 -z 18 --date 2024-12-07 --stac -o scene.tif

# 4. 启动本地 XYZ / WMTS（512px 96 DPI）实时瓦片与控制面服务供 QGIS 接入
gehi serve --port 8765 --no-auth
```

```python
import gehi

with gehi.Client() as client:
    avail = client.query_availability((116.385, 39.900, 116.400, 39.915), zoom=17, source="all")
    report = client.download_geotiff(
        (116.385, 39.900, 116.400, 39.915), zoom=18, date="2024-12-07", out_path="scene.tif", stac_json=True
    )
    print(report["width"], report["height"], report["effective_compression"])
```

## 实测性能

Windows x86_64、单代理、`--cache meta`、0 限流 / 0 报错：

| 测试负载 | 耗时 / 吞吐 | 说明 |
| :--- | :--- | :--- |
| 2,296 张 z18 瓦片（14336×10496 px），`jpeg-passthrough` | **5.77 s**（398 tiles/s） | 输出 44.1 MiB（较 Deflate 小 6.8×），峰值 180.6 MiB RSS |
| 100 多边形 × 3 期（`batch --pack gpkg`，冷缓存） | **11.39 s**（100/100） | 流式原子 SQLite 落盘，零临时文件残留 |
| 批处理 `--resume`（100/100 已完成） | **85 ms**（3.1 MiB RSS） | 0 次 HTTP 请求，幂等跳过 |
| Esri Wayback `dates`（并行 Skip-Chain） | **3.44 s**（14 个版本） | 较串行扫描提速约 7–8× |

## 按需文档导航

| 主题 | 文档入口 |
| :--- | :--- |
| CLI 全命令、全局参数、`--spec` 与 `--proxy-file` | [skills/gehi/references/recipes.md](skills/gehi/references/recipes.md) |
| Python SDK（三层 API、NumPy、GeoDataFrame、STAC） | [skills/gehi/references/python-api.md](skills/gehi/references/python-api.md) |
| 退出码、`gehi doctor` 排错、多代理池与断点续传 | [skills/gehi/references/troubleshooting.md](skills/gehi/references/troubleshooting.md) |
| AI Agent Skill 安装协议、工作流与架构 | [docs/agent-skill.md](docs/agent-skill.md) · [skills/gehi/SKILL.md](skills/gehi/SKILL.md) |
| 可运行 Python 示例脚本 | [examples/quick_download.py](examples/quick_download.py) · [examples/batch_catalog_pipeline.py](examples/batch_catalog_pipeline.py) |
| 源码编译与 Workspace 架构 | [docs/development.md](docs/development.md) |
| 版本更新日志 | [CHANGELOG.md](CHANGELOG.md) |

## 致谢与许可

受 [GEHistoricalImagery](https://github.com/Mbucari/GEHistoricalImagery) 等开源研究启发；本项目仅面向学术研究、教育与合规遥感分析，影像版权归各自原始提供商所有。基于 [MIT License](LICENSE) 开源。
