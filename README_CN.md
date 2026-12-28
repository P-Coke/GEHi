# GEHi

[![CI](https://github.com/P-Coke/GEHi/actions/workflows/ci.yml/badge.svg)](https://github.com/P-Coke/GEHi/actions/workflows/ci.yml)
[![PyPI](https://img.shields.io/pypi/v/gehi)](https://pypi.org/project/gehi/)
[![Release](https://img.shields.io/github/v/release/P-Coke/GEHi)](https://github.com/P-Coke/GEHi/releases)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

**[English](README.md) | 简体中文**

高性能、轻量化的历史卫星影像工具套件，统一支持 **Google Earth** 与 **Esri World Imagery Wayback** 历史影像的浏览、查询与下载。

本仓库包含四个核心模块：

1. [AI Agent Skill](#1-ai-agent-skill)（`skills/gehi/`）
2. [QGIS 插件](#2-qgis-插件)（`qgis/gehi_qgis/`）
3. [命令行工具 CLI](#3-命令行工具-cli)（`crates/gehi-cli/`）
4. [Python 库](#4-python-库)（`crates/gehi-py/`）

---

## 1. AI Agent Skill

让 AI Agent（Claude Code、Codex、Cursor、Antigravity 等）直接完成历史日期查询、覆盖率汇总、影像下载与批量导出：

```bash
npx skills add P-Coke/GEHi -g
python <installed-skill-dir>/scripts/ensure_gehi.py --install cli
```

- Claude Code：`/plugin marketplace add P-Coke/GEHi` → `/plugin install gehi@gehi`
- Skill 入口与配置指南：[skills/gehi/SKILL.md](skills/gehi/SKILL.md) · [docs/agent-skill.md](docs/agent-skill.md)

## 2. QGIS 插件

面向 **QGIS 3.40–4.0+** 的交互式历史影像浏览与导出插件（`qgis/gehi_qgis/`，兼容 Qt5 / Qt6，零第三方 Python 依赖）：

- 支持悬浮/停靠双源时间轴（Google Earth、Esri Wayback 及聚合模式）、自动轮播与尺度锁定
- 支持 A/B 卷帘与闪烁对比、瓦片质检网格（QA Grid）叠加、当前期快照固化及 `.qgz` 工程自动重连
- 支持画布点位瓦片识别（Identify）、历史缩略图胶片条与多层级元数据展开树
- 内置快捷导出弹窗、网络/缓存诊断设置面板及 4 个 Processing 处理工具箱算法（`download`、`catalog`、`batch`、`qa_grid`）

**安装方式（任选其一）：**

1. **自定义插件仓库（推荐，支持一键更新）**：在 QGIS 打开 **插件 → 管理并安装插件 → 设置 → 添加**，填入仓库地址：
   ```text
   https://github.com/P-Coke/GEHi/releases/latest/download/plugins.xml
   ```
   随后在插件列表中搜索安装 **GEHi Historical Imagery**。
2. **从 ZIP 安装**：前往 [GitHub Releases](https://github.com/P-Coke/GEHi/releases) 下载 `gehi_qgis-<version>.zip`，在 QGIS 中选择 **插件 → 管理并安装插件 → 从 ZIP 安装**。

安装后点击工具栏 GEHi 图标或按 `Ctrl+Alt+G` 即可启动；若本机尚未安装 `gehi` 命令行程序，首次启动时插件会引导自动下载并校验安装。

## 3. 命令行工具 CLI

单文件跨平台可执行程序（`gehi` / `gehi.exe`），可在 [GitHub Releases](https://github.com/P-Coke/GEHi/releases) 直接下载。

```bash
# 检查网络连通性与本地环境
gehi doctor

# 联合查询 Google Earth 与 Esri Wayback 可用历史日期
gehi dates --bbox 116.385,39.900,116.400,39.915 -z 17 --source all

# 下载 GeoTIFF（同时支持 --cog、--pack gpkg|mbtiles、--stac 等）
gehi download --bbox 116.385,39.900,116.400,39.915 -z 18 --date 2024-12-07 -o scene.tif

# 启动本地 XYZ / WMTS 瓦片服务供桌面 GIS 接入
gehi serve --port 8765 --no-auth
```

完整子命令与批量导出用法见 [skills/gehi/references/recipes.md](skills/gehi/references/recipes.md)。

## 4. Python 库

支持 Python 3.9+（Windows / Linux / macOS）：

```bash
pip install gehi
```

```python
import gehi

with gehi.Client() as client:
    dates = client.query_availability((116.385, 39.900, 116.400, 39.915), zoom=17, source="all")
    report = client.download_geotiff(
        (116.385, 39.900, 116.400, 39.915), zoom=18, date="2024-12-07", out_path="scene.tif"
    )
    print(report["width"], report["height"], report["out_path"])
```

支持直接读取 NumPy 数组（`read_array`）、GeoPandas / 多格式矢量查片与批量下载、点位识别（`identify_point`）及 STAC 导出。详见 [skills/gehi/references/python-api.md](skills/gehi/references/python-api.md) 与 [examples/](examples/)。

---

## 更多文档

- [常见问题与退出码说明](skills/gehi/references/troubleshooting.md)
- [从源码编译](docs/development.md)
- [更新日志](CHANGELOG.md)

## 许可与声明

本项目仅面向学术研究、教育与合规遥感分析，影像版权归各自原始提供商所有。基于 [MIT License](LICENSE) 开源。
